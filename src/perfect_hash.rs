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
use crate::arena::{StringArena, rank_bits, rank_bytes};
use crate::blob::SharedBytes;
use crate::hash::{hash_key_bytes, hash_pair_bytes, own_hash_key_bytes, own_hash_pair_bytes};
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
/// 5.2's revision, written only when a build asks for what `BMP9` cannot hold: the index's own
/// hash, ids in key order, or both. `[magic 4][n u64][mph_len u64][side_len u32][flags u8]
/// [rank_bytes u8][0 u16][payload u64][check u32]`, then `BMP9`'s sections with the rank → slot
/// table between the arena and the side table. A reader from before it refuses the magic.
const MAGIC_VA: &[u8; 4] = b"BMPA";
const HEADER_VA: usize = 40;
const CHECKED_VA: usize = 36;
/// Flags of a `BMPA` header. A blob that sets neither of the first two is a `BMP9` blob under
/// another magic, and is refused rather than read two ways.
const OWN_HASH: u8 = 1;
const SORTED_IDS: u8 = 2;
const KEY_LOOKUP: u8 = 4;
/// Zero bytes behind the rank → slot table, so that the eight-byte read of its last entry stays in
/// the table.
const INVERSE_PAD: usize = 7;
const SIDE_ENTRY: usize = 12; // hash u64 + id u32
/// "No key assigned to this slot yet" while a build fills its slot → key-index table. Never a real
/// index: `build` rejects `n > u32::MAX`, so the largest index a key can have is `u32::MAX - 1`.
const NO_KEY: u32 = u32::MAX;

/// The header, from the values that vary: `BMP9`'s when `flags` is zero, `BMPA`'s otherwise. Shared
/// by [`PerfectHashIndex::to_bytes`] and the streaming
/// [`build_to_file`](PerfectHashIndex::build_to_file), which assembles the same blob without ever
/// holding the index — one writer of this layout, so the two cannot drift.
fn header_bytes(flags: u8, n: usize, mph_len: usize, side_len: usize, payload: u64) -> Vec<u8> {
    let (magic, checked) = if flags == 0 {
        (MAGIC_V9, CHECKED_V5)
    } else {
        (MAGIC_VA, CHECKED_VA)
    };
    let mut header = Vec::with_capacity(checked + 4);
    header.extend_from_slice(magic);
    header.extend_from_slice(&(n as u64).to_le_bytes());
    header.extend_from_slice(&(mph_len as u64).to_le_bytes());
    header.extend_from_slice(&(side_len as u32).to_le_bytes());
    if flags != 0 {
        let rank_w = if flags & SORTED_IDS != 0 {
            rank_bytes(n)
        } else {
            0
        };
        header.extend_from_slice(&[flags, rank_w as u8, 0, 0]);
    }
    header.extend_from_slice(&payload.to_le_bytes());
    let check = crate::blob::hash_bytes(&header[..checked]) as u32;
    header.extend_from_slice(&check.to_le_bytes());
    header
}

/// Write the rank → slot table of `n` keys into `table`, zeroed and [`inverse_len`] long, from
/// `(slot, rank)` pairs: [`rank_bits`] a slot, packed, then [`INVERSE_PAD`] zeros.
fn fill_inverse(table: &mut [u8], n: usize, pairs: impl Iterator<Item = (usize, u32)>) {
    let bits = u64::from(rank_bits(n));
    for (slot, rank) in pairs {
        let bit = u64::from(rank) * bits;
        let at = (bit / 8) as usize;
        let word = u64::from_le_bytes(table[at..at + 8].try_into().unwrap());
        let word = word | (slot as u64) << (bit % 8);
        table[at..at + 8].copy_from_slice(&word.to_le_bytes());
    }
}

/// The rank → slot table of an index whose slots hold the ranks `order`, if `flags` ask for one.
fn inverse_for(flags: u8, order: &[u32]) -> Option<SharedBytes> {
    if flags & KEY_LOOKUP == 0 {
        return None;
    }
    let n = order.len();
    let mut table = vec![0u8; inverse_len(n).expect("a built index's table fits in memory")];
    fill_inverse(&mut table, n, order.iter().copied().enumerate());
    Some(SharedBytes::from_owned(table))
}

/// The length of the rank → slot table of `n` keys; `None` past the platform's `usize`.
fn inverse_len(n: usize) -> Option<usize> {
    n.checked_mul(rank_bits(n) as usize)?
        .div_ceil(8)
        .checked_add(INVERSE_PAD)
}

/// The slot whose key has rank `rank`, from a table [`inverse_table`] wrote for `n` keys.
fn slot_of_rank(table: &[u8], n: usize, rank: usize) -> Option<usize> {
    if rank >= n {
        return None;
    }
    let bits = u64::from(rank_bits(n));
    let bit = rank as u64 * bits;
    let at = (bit / 8) as usize;
    let word = u64::from_le_bytes(table[at..at + 8].try_into().unwrap());
    Some(((word >> (bit % 8)) & ((1 << bits) - 1)) as usize)
}

#[cfg(test)]
thread_local! {
    /// Keys `run_lookup` has compared on this thread: what the bound on a run's compares is
    /// tested against.
    static RUN_COMPARES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Header + owned sections (MPH buffer, side buffer) of a serialised blob.
type SerialisedParts = (Vec<u8>, Vec<u8>, Vec<u8>);

/// The key hash a [`PerfectHashIndex`] is built on.
///
/// The hash is part of the blob: an index answers only under the hash it was built with, and a
/// blob names its own, so a reader needs no option to load either.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HashRevision {
    /// 5.0's, which the four hash indexes share: what [`PerfectHashIndex::build`] uses, in a blob
    /// every 5.x reads.
    #[default]
    Shared,
    /// The index's own: 5.0's up to 16 bytes, 4.x's folded products above, which take fewer
    /// instructions on a long key. It is weaker only where this index needs no strength, since
    /// every lookup compares the key it lands on: keys of 97 bytes and more can be made to share
    /// it at will, and such keys share a slot as a run sorted by key, which a lookup searches by
    /// bisection. Its blob loads in 5.2 and later.
    Own,
}

/// How [`PerfectHashIndex::build_with_options`] and
/// [`build_to_file_with_options`](PerfectHashIndex::build_to_file_with_options) build. The
/// default is what [`PerfectHashIndex::build`] does, and writes the blob it writes; any other
/// choice of `sorted_ids` or `hash` writes a blob that 5.2 and later load.
///
/// ```
/// use lexindex::{HashRevision, PerfectHashIndex, PerfectHashOptions};
///
/// let options = PerfectHashOptions::new()
///     .with_sorted_ids(true)
///     .with_hash(HashRevision::Own);
/// let idx = PerfectHashIndex::build_with_options(["pear", "apple", "fig"], options)?;
/// assert_eq!(idx.id("apple"), Some(0));
/// assert_eq!(idx.id("fig"), Some(1));
/// assert_eq!(idx.key(2), Some("pear"));
/// assert_eq!(idx.options(), options);
/// # Ok::<(), lexindex::IndexError>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct PerfectHashOptions {
    /// Ids in key order: a key's id is its rank among the keys, by bytes, as in
    /// [`StringIndex`](crate::StringIndex). The rank is stored beside each key in the fewest whole
    /// bytes that hold `n - 1` (three up to 16.7 M keys), and `id` reads it with the key it
    /// compares. Off, ids are the perfect hash's slots.
    pub sorted_ids: bool,
    /// With sorted ids, keep the table from id to slot that [`PerfectHashIndex::key`] reads:
    /// `⌈log₂ n⌉` bits a key. Off, `key` answers `None` and the index cannot be compacted under
    /// an [`Overlay`](crate::Overlay). Without sorted ids the slot is the id, and this changes
    /// nothing.
    pub key_lookup: bool,
    /// One byte a key that turns most misses away before the key is read — see
    /// [`PerfectHashIndex::build_with_fingerprints`].
    pub fingerprints: bool,
    /// The key hash; see [`HashRevision`].
    pub hash: HashRevision,
}

impl Default for PerfectHashOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl PerfectHashOptions {
    /// What [`PerfectHashIndex::build`] does: slot ids, the shared hash, no fingerprints.
    pub const fn new() -> Self {
        Self {
            sorted_ids: false,
            key_lookup: true,
            fingerprints: false,
            hash: HashRevision::Shared,
        }
    }

    /// The same options with ids in key order or not.
    pub const fn with_sorted_ids(self, sorted_ids: bool) -> Self {
        Self { sorted_ids, ..self }
    }

    /// The same options, keeping the id → key table of sorted ids or not.
    pub const fn with_key_lookup(self, key_lookup: bool) -> Self {
        Self { key_lookup, ..self }
    }

    /// The same options with fingerprints or not.
    pub const fn with_fingerprints(self, fingerprints: bool) -> Self {
        Self {
            fingerprints,
            ..self
        }
    }

    /// The same options under `hash`.
    pub const fn with_hash(self, hash: HashRevision) -> Self {
        Self { hash, ..self }
    }

    /// The `BMPA` flags these options write; zero for a `BMP9` blob.
    fn flags(self) -> u8 {
        let own = if self.hash == HashRevision::Own {
            OWN_HASH
        } else {
            0
        };
        let sorted = if self.sorted_ids {
            SORTED_IDS | if self.key_lookup { KEY_LOOKUP } else { 0 }
        } else {
            0
        };
        own | sorted
    }

    /// The options a header's flags and fingerprints stand for.
    fn of_flags(flags: u8, fingerprints: bool) -> Self {
        Self {
            sorted_ids: flags & SORTED_IDS != 0,
            key_lookup: flags & SORTED_IDS == 0 || flags & KEY_LOOKUP != 0,
            fingerprints,
            hash: if flags & OWN_HASH != 0 {
                HashRevision::Own
            } else {
                HashRevision::Shared
            },
        }
    }
}

/// What `id` does, picked once at load from the blob's flags and its arena: the hash it computes,
/// whether the slot it lands on is the id or holds it, and whether a fingerprint gates the compare.
/// All three in one byte, so that `id` picks its path with one jump: a test for each was two
/// instructions a lookup more. The discriminant spells them as bits, own hash 1, ranked 2,
/// fingerprints 4, so that `key` tests one: a `matches!` of the four ranked kinds compiled to six
/// instructions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum Lookup {
    /// `BMP9`'s, as `SharedFp` is.
    Shared = 0,
    Own = 1,
    SharedRanked = 2,
    OwnRanked = 3,
    SharedFp = 4,
    OwnFp = 5,
    SharedRankedFp = 6,
    OwnRankedFp = 7,
}

impl Lookup {
    fn of(flags: u8, fingerprints: bool) -> Self {
        let own = flags & OWN_HASH != 0;
        match (own, flags & SORTED_IDS != 0, fingerprints) {
            (false, false, false) => Self::Shared,
            (true, false, false) => Self::Own,
            (false, true, false) => Self::SharedRanked,
            (true, true, false) => Self::OwnRanked,
            (false, false, true) => Self::SharedFp,
            (true, false, true) => Self::OwnFp,
            (false, true, true) => Self::SharedRankedFp,
            (true, true, true) => Self::OwnRankedFp,
        }
    }

    fn own(self) -> bool {
        matches!(
            self,
            Self::Own | Self::OwnRanked | Self::OwnFp | Self::OwnRankedFp
        )
    }

    fn ranked(self) -> bool {
        self as u8 & 2 != 0
    }

    /// Whether the blob is `BMP9`'s.
    fn v9(self) -> bool {
        matches!(self, Self::Shared | Self::SharedFp)
    }

    fn find(self) -> Find {
        match self {
            Self::Shared => PerfectHashIndex::find::<false, false, false>,
            Self::Own => PerfectHashIndex::find::<true, false, false>,
            Self::SharedRanked => PerfectHashIndex::find::<false, true, false>,
            Self::OwnRanked => PerfectHashIndex::find::<true, true, false>,
            Self::SharedFp => PerfectHashIndex::find::<false, false, true>,
            Self::OwnFp => PerfectHashIndex::find::<true, false, true>,
            Self::SharedRankedFp => PerfectHashIndex::find::<false, true, true>,
            Self::OwnRankedFp => PerfectHashIndex::find::<true, true, true>,
        }
    }
}

/// [`PerfectHashIndex::id_bytes`] for one [`Lookup`].
type Find = fn(&PerfectHashIndex, &[u8]) -> Option<u32>;

/// The slot hash under the hash `OWN` names.
#[inline(always)]
fn slot_hash<const OWN: bool>(key: &[u8]) -> u64 {
    if OWN {
        own_hash_key_bytes(key)
    } else {
        hash_key_bytes(key)
    }
}

/// The slot hash and the second hash, under the hash `OWN` names.
#[inline(always)]
fn hash_pair_of<const OWN: bool>(key: &[u8]) -> (u64, u64) {
    if OWN {
        own_hash_pair_bytes(key)
    } else {
        hash_pair_bytes(key)
    }
}

/// [`hash_pair_of`] for a build, which picks the hash at run time.
fn pair_under(hash: HashRevision, key: &[u8]) -> (u64, u64) {
    match hash {
        HashRevision::Shared => hash_pair_bytes(key),
        HashRevision::Own => own_hash_pair_bytes(key),
    }
}

/// [`slot_hash`] for a build, which picks the hash at run time.
fn slot_hash_under(hash: HashRevision, key: &[u8]) -> u64 {
    match hash {
        HashRevision::Shared => hash_key_bytes(key),
        HashRevision::Own => own_hash_key_bytes(key),
    }
}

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
    /// The keys' bytes and the ranks in front of them.
    data_len: usize,
    /// Bytes of the rank in front of each key; zero without sorted ids.
    rank_w: usize,
    /// What pass one hashed the keys with, for pass two to check them by.
    hash: HashRevision,
    /// [`SPILL_WINDOW`] in every build; a handful of bytes in the tests, so the windowed fill is
    /// exercised by the same code path rather than by a `cfg(test)` copy of it.
    window: usize,
}

#[cfg(feature = "mmap")]
impl ArenaLayout<'_> {
    /// The byte range the key at slot `slot` occupies in the file.
    fn span(&self, slot: usize) -> std::ops::Range<usize> {
        let (lo, hi) = StringArena::span_at(self.prefix, self.tail, self.tag, slot);
        let at = self.data_start + self.rank_w * (slot + 1);
        at + lo as usize..at + hi as usize
    }

    /// [`span`](Self::span) with the rank in front of the key.
    fn record(&self, slot: usize) -> std::ops::Range<usize> {
        let span = self.span(slot);
        span.start - self.rank_w..span.end
    }

    /// Which window slot `slot` is filled in. Clamped because a zero-length key at the very end of
    /// the arena starts exactly at `data_len`, one past the last window.
    fn window_of(&self, slot: usize, windows: usize) -> usize {
        let off = self.record(slot).start - self.data_start;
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
    let (hash, fingerprint) = pair_under(layout.hash, key.as_bytes());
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
        region_len[layout.window_of(slot, windows)] += SLOT_TAG + layout.record(slot).len();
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
        out.extend_from_slice(&(i as u32).to_le_bytes()[..layout.rank_w]);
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
            let record = layout.record(u32::from_le_bytes(tag) as usize);
            left -= SLOT_TAG + record.len();
            reader.read_exact(&mut map[record])?;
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
    flags: u8, // zero for `BMP9`
    inverse: Option<SharedBytes>,
}

/// An immutable minimal-perfect-hash dictionary: exact `string → dense id` with reverse lookup.
pub struct PerfectHashIndex {
    mph: Option<Mphf>,  // over one hash per distinct hash value; None iff empty
    arena: StringArena, // slot → key (also verifies membership); slots [m, n) are the side keys
    n: usize,
    // (hash, slot) for every key whose hash collides with another key's, sorted: by slot in a
    // `BMP9` blob, by key in a `BMPA` one; almost always empty.
    side: Vec<(u64, u32)>,
    lookup: Lookup,
    // `find` for `lookup`. A call through it is one jump; a `match` on `lookup` inside `id` was
    // four instructions more a lookup, and its eight paths in one body saved registers that each
    // alone does not need.
    find: Find,
    // rank → slot, `rank_bits(n)` bits an entry, behind which `INVERSE_PAD` zeros: sorted ids
    // with key lookup only.
    inverse: Option<SharedBytes>,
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
        Self::build_with(items, PerfectHashOptions::new())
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
        Self::build_with(items, PerfectHashOptions::new().with_fingerprints(true))
    }

    /// [`build`](Self::build) as `options` say: ids in key order, the index's own hash, or
    /// fingerprints. See [`PerfectHashOptions`].
    ///
    /// With sorted ids an `id` costs what it costs without them but for the read of the rank,
    /// which is stored beside the key the lookup compares anyway; `key` takes one read more, of
    /// the table from id to slot.
    pub fn build_with_options<I, S>(
        items: I,
        options: PerfectHashOptions,
    ) -> Result<Self, IndexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::build_with(items, options)
    }

    fn build_with<I, S>(items: I, options: PerfectHashOptions) -> Result<Self, IndexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let fingerprints = options.fingerprints;
        let flags = options.flags();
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
            // A valid arena of no keys, in the layout asked for.
            let fps = fingerprints.then_some(&[][..]);
            let arena = StringArena::build_exact(Vec::<&str>::new(), 0, 0, fps);
            let inverse = inverse_for(flags, &[]);
            return Ok(Self::of_parts(None, arena, 0, Vec::new(), flags, inverse));
        }
        // The arena holds every key exactly once, so the sum of the key lengths *is* its data
        // length — free here, because this pass already has each key in hand, and it saves the
        // arena a walk in slot order that would otherwise cost a cache miss per key.
        let mut data_len = 0usize;
        let mut fps: Option<Vec<u8>> = fingerprints.then(|| Vec::with_capacity(n));
        let hashes: Vec<u64> = keys
            .iter()
            .map(|k| {
                let key = k.as_ref().as_bytes();
                data_len += key.len();
                match &mut fps {
                    Some(fps) => {
                        let (h, fp) = pair_under(options.hash, key);
                        fps.push(fp as u8);
                        h
                    }
                    None => slot_hash_under(options.hash, key),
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
            return Self::build_with_collisions(keys, hashes, fps, data_len, flags);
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
        let arena = StringArena::build_cheapest(
            &keys,
            &by_slot,
            data_len,
            fps_by_slot.as_deref(),
            flags & SORTED_IDS != 0,
        );
        let inverse = inverse_for(flags, &by_slot);
        Ok(Self::of_parts(
            Some(mph),
            arena,
            n,
            Vec::new(),
            flags,
            inverse,
        ))
    }

    /// The index over its parts, `id`'s path picked from `flags` and the arena's fingerprints.
    fn of_parts(
        mph: Option<Mphf>,
        arena: StringArena,
        n: usize,
        side: Vec<(u64, u32)>,
        flags: u8,
        inverse: Option<SharedBytes>,
    ) -> Self {
        let lookup = Lookup::of(flags, arena.has_fingerprints());
        Self {
            mph,
            arena,
            n,
            side,
            lookup,
            find: lookup.find(),
            inverse,
        }
    }

    /// The build path for a key set in which at least two distinct keys share a slot hash. One
    /// representative per distinct hash value builds the MPH — the least of its keys — and the
    /// colliding leftovers get tail slots `[m, n)` in key order and are found through the side
    /// table instead. Split out of [`build`](Self::build) because it costs memory — the
    /// `(hash, index)` partition — that the overwhelmingly common case must not pay.
    #[cold]
    fn build_with_collisions<S: AsRef<str>>(
        keys: Vec<S>,
        hashes: Vec<u64>,
        fps: Option<Vec<u8>>,
        data_len: usize,
        flags: u8,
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
        let arena = StringArena::build_cheapest(
            &keys,
            &order,
            data_len,
            fps_by_slot.as_deref(),
            flags & SORTED_IDS != 0,
        );
        let mut side: Vec<(u64, u32)> = extras
            .iter()
            .enumerate()
            .map(|(j, &(h, _))| (h, (m + j) as u32))
            .collect();
        // By hash, for the binary search in `side_lookup`; within a hash the slots follow the
        // keys, so this is the order `run_lookup` bisects as well.
        side.sort_unstable();
        let inverse = inverse_for(flags, &order);
        Ok(Self::of_parts(Some(mph), arena, n, side, flags, inverse))
    }

    /// Ids of keys whose 64-bit hash collides with another key's live here, off the hot path: the
    /// probe runs only after the arena comparison has already missed (or, for `id_unchecked`, only
    /// when the table is non-empty — i.e. for indexes that actually contain a collision).
    #[cold]
    fn side_lookup(&self, h: u64, key: &[u8]) -> Option<u32> {
        if !self.lookup.v9() {
            return self.run_lookup(h, key);
        }
        let start = self.side.partition_point(|e| e.0 < h);
        self.side[start..]
            .iter()
            .take_while(|e| e.0 == h)
            .find(|e| self.arena.holds(e.1 as usize, key))
            .map(|e| e.1)
    }

    /// [`side_lookup`](Self::side_lookup) of a `BMPA` blob, whose keys sharing a hash are a run
    /// sorted by key: bisection, so at most `⌊log₂ r⌋ + 1` compares for the `r` keys of the run
    /// beside the slot's. The own hash needs it — keys of 97 bytes and more can be made to share
    /// it at will — and a run of `r` would otherwise cost `r` compares a miss.
    fn run_lookup(&self, h: u64, key: &[u8]) -> Option<u32> {
        let start = self.side.partition_point(|e| e.0 < h);
        let run = &self.side[start..];
        let run = &run[..run.partition_point(|e| e.0 == h)];
        let (mut lo, mut hi) = (0, run.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let slot = run[mid].1 as usize;
            #[cfg(test)]
            RUN_COMPARES.with(|c| c.set(c.get() + 1));
            match self.arena.bytes_of(slot)?.cmp(key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return self.id_of_slot(slot),
            }
        }
        None
    }

    /// The id of the key at `slot`: the slot itself, or under sorted ids the rank stored beside
    /// the key.
    #[inline(always)]
    fn id_of_slot(&self, slot: usize) -> Option<u32> {
        if self.lookup.ranked() {
            self.arena.rank_at(slot)
        } else {
            Some(slot as u32)
        }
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

    /// The options the index was built with, as its blob records them: what
    /// [`build_with_options`](Self::build_with_options) takes to build another like it.
    pub fn options(&self) -> PerfectHashOptions {
        let own = if self.lookup.own() { OWN_HASH } else { 0 };
        let sorted = if self.lookup.ranked() { SORTED_IDS } else { 0 };
        let key_lookup = if self.inverse.is_some() {
            KEY_LOOKUP
        } else {
            0
        };
        PerfectHashOptions::of_flags(own | sorted | key_lookup, self.has_fingerprints())
    }

    /// Dense id of `key`, or `None` if absent (membership is verified against the stored key).
    #[inline]
    pub fn id(&self, key: &str) -> Option<u32> {
        self.id_bytes(key.as_bytes())
    }

    /// [`id`](Self::id) over the key's bytes.
    #[inline(always)]
    pub(crate) fn id_bytes(&self, key: &[u8]) -> Option<u32> {
        (self.find)(self, key)
    }

    /// [`id_bytes`](Self::id_bytes) under the hash `OWN` names, with ids the slots or, when
    /// `RANKED`, the ranks beside the keys, and the compare gated by a fingerprint when `FP`.
    #[inline(always)]
    fn find<const OWN: bool, const RANKED: bool, const FP: bool>(&self, key: &[u8]) -> Option<u32> {
        let (h, fp) = if FP {
            let (h, fp) = hash_pair_of::<OWN>(key);
            (h, fp as u8)
        } else {
            (slot_hash::<OWN>(key), 0)
        };
        let slot = self.slot_for(h)?;
        if RANKED {
            let rank = if FP {
                self.arena.rank_if_holds_matching(slot, key, fp)
            } else {
                self.arena.rank_if_holds(slot, key)
            };
            if rank.is_some() {
                return rank;
            }
        } else if if FP {
            self.arena.holds_matching(slot, key, fp)
        } else {
            self.arena.holds(slot, key)
        } {
            return Some(slot as u32);
        }
        self.absent_or_collided::<OWN>(key)
    }

    /// Only after the compare, so that a hit does not ask and the hash need not stay live for a
    /// probe that next to no index can make.
    #[inline(always)]
    fn absent_or_collided<const OWN: bool>(&self, key: &[u8]) -> Option<u32> {
        if self.side.is_empty() {
            return None;
        }
        self.side_lookup(slot_hash::<OWN>(key), key)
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
        let own = self.lookup.own();
        let mut hashes: Vec<u64> = Vec::with_capacity(n);
        let mut fps: Vec<u8> = Vec::with_capacity(if fingerprints { n } else { 0 });
        for i in 0..n {
            if i + AHEAD < n {
                crate::blob::prefetch_key(key(i + AHEAD));
            }
            if fingerprints {
                let (h, fp) = if own {
                    hash_pair_of::<true>(key(i))
                } else {
                    hash_pair_of::<false>(key(i))
                };
                hashes.push(h);
                fps.push(fp as u8);
            } else if own {
                hashes.push(slot_hash::<true>(key(i)));
            } else {
                hashes.push(slot_hash::<false>(key(i)));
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
                let hit = span
                    .filter(|&sp| self.arena.bytes_at(sp) == Some(key(i)))
                    .and_then(|_| self.id_of_slot(slot as usize));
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
    ///
    /// Under sorted ids the id is the rank stored beside the slot's key, read without the compare.
    #[inline]
    pub fn id_unchecked(&self, key: &str) -> u32 {
        let key = key.as_bytes();
        match self.lookup {
            Lookup::Shared | Lookup::SharedFp => self.unchecked::<false>(key),
            Lookup::Own | Lookup::OwnFp => self.unchecked::<true>(key),
            Lookup::SharedRanked | Lookup::SharedRankedFp => self.rank_unchecked::<false>(key),
            Lookup::OwnRanked | Lookup::OwnRankedFp => self.rank_unchecked::<true>(key),
        }
    }

    #[inline(always)]
    fn unchecked<const OWN: bool>(&self, key: &[u8]) -> u32 {
        let h = slot_hash::<OWN>(key);
        if !self.side.is_empty() {
            if let Some(id) = self.side_lookup(h, key) {
                return id;
            }
        }
        self.slot_for(h).unwrap_or(0) as u32
    }

    #[inline(always)]
    fn rank_unchecked<const OWN: bool>(&self, key: &[u8]) -> u32 {
        let h = slot_hash::<OWN>(key);
        if !self.side.is_empty() {
            if let Some(id) = self.side_lookup(h, key) {
                return id;
            }
        }
        self.slot_for(h)
            .and_then(|slot| self.arena.rank_at(slot))
            .unwrap_or(0)
    }

    /// Whether `key` is present.
    pub fn contains(&self, key: &str) -> bool {
        self.id(key).is_some()
    }

    /// Key for `id`, or `None` if out of range — and under sorted ids built without
    /// [`key_lookup`](PerfectHashOptions::key_lookup), for every id.
    pub fn key(&self, id: u32) -> Option<&str> {
        // One `str_at` behind both arms: with a copy in each, the ranked arm's validated the key
        // in a loop that kept its bounds checks, 33 instructions more on a million UUIDs.
        let span = if self.lookup.ranked() {
            let table = self.inverse.as_ref()?;
            self.arena
                .span_in::<true>(slot_of_rank(table.as_ref(), self.n, id as usize)?)
        } else {
            self.arena.span_in::<false>(id as usize)
        }?;
        self.arena.str_at(span)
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
        payload.update(self.inverse_bytes());
        payload.update(&side_buf);
        let flags = self.options().flags();
        let header = header_bytes(
            flags,
            self.n,
            mph_buf.len(),
            self.side.len(),
            payload.finish(),
        );
        Ok((header, mph_buf, side_buf))
    }

    /// The rank → slot table as the blob holds it; empty when there is none.
    fn inverse_bytes(&self) -> &[u8] {
        self.inverse.as_ref().map_or(&[], |t| t.as_ref())
    }

    /// Serialise to a self-describing blob: `[magic "BMP5"][n u64][mph_len u64][side_len u32]
    /// [payload u64][check u32][MPH blob][arena bytes][side entries]`. Reloading queries correctly
    /// because the key hash is version-stable. `check` is a hash of the preceding header bytes and
    /// `payload` a streaming hash of everything after the header, so a blob that lost bytes in
    /// transit fails cleanly at load; the MPH region carries its own header and validates its own
    /// lengths, which is what makes [`from_bytes`](Self::from_bytes) a safe fn.
    pub fn to_bytes(&self) -> Result<Vec<u8>, IndexError> {
        let (header, mph_buf, side_buf) = self.serialised_parts()?;
        let mut out = Vec::with_capacity(self.serialized_len()?);
        out.extend_from_slice(&header);
        out.extend_from_slice(&mph_buf);
        out.extend_from_slice(self.arena.as_bytes());
        out.extend_from_slice(self.inverse_bytes());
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
        let header = if self.lookup.v9() {
            HEADER_V5
        } else {
            HEADER_VA
        };
        Ok(header
            + mph
            + self.arena.as_bytes().len()
            + self.inverse_bytes().len()
            + self.side.len() * SIDE_ENTRY)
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
        // too. It says what the checked read says, whatever that is; under sorted ids, with the
        // rank the checked read finds.
        let arena = &frame.arena;
        for i in [0, frame.n / 2, frame.n.saturating_sub(1), frame.n] {
            let stored = arena.span(i).and_then(|span| arena.bytes_at(span));
            let key = stored.unwrap_or(b"");
            let matching = arena
                .span_matching(i, 0)
                .and_then(|span| arena.bytes_at(span));
            if frame.flags & SORTED_IDS != 0 {
                let rank = arena.rank_at(i);
                assert_eq!(arena.rank_if_holds(i, key), stored.and(rank));
                let fp_rank = rank.filter(|_| matching == Some(key));
                assert_eq!(arena.rank_if_holds_matching(i, key, 0), fp_rank);
                assert!(rank.is_none_or(|r| (r as usize) < frame.n));
            } else {
                assert_eq!(arena.holds(i, key), stored.is_some());
                assert_eq!(arena.holds_matching(i, key, 0), matching == Some(key));
            }
        }
        true
    }

    /// Load `bytes` both ways -- checked, and without the payload checksum as `load_mmap` loads --
    /// and query what loaded; `true` if the checked way did. The perfect hash, its remap and the
    /// side table are read past the framing, and a crafted blob may answer wrong ids, never ids
    /// outside `[0, n)`: every stored key is read back and asked for, beside a fixed set of
    /// strangers, through `id`, `id_unchecked` and `ids_of`. A `BMPA` blob's ranks and its rank →
    /// slot table are bounded where these read them, so the keys of a few slots are asked for too
    /// (a ranked index without key lookup reads back none), and `ids_of` must agree with `id`.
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
            for slot in [0, n / 2, n.saturating_sub(1)] {
                probes.extend(idx.arena.get(slot).map(str::to_owned));
            }
            assert_eq!(idx.key(n as u32), None, "key({n})");
            let ids: Vec<Option<u32>> = probes.iter().map(|q| idx.id(q)).collect();
            for (q, id) in probes.iter().zip(&ids) {
                assert!(id.is_none_or(|id| (id as usize) < n), "id({q:?})");
                assert!(
                    (idx.id_unchecked(q) as usize) < n.max(1),
                    "id_unchecked({q:?})"
                );
            }
            assert_eq!(idx.ids_of(&probes), ids);
        }
        checked.is_some()
    }

    /// Every remap entry of a build over `remapped` at each boundary value in turn
    /// ([`Mphf::with_remap_boundaries`]), written out, and every byte position of a build over
    /// `small` overwritten with each ([`crate::blob::fuzz_overwrites`]): each copy loaded and
    /// queried by [`fuzz_load_and_query`](Self::fuzz_load_and_query). How many of each ran.
    ///
    /// The overwrites run over three `BMPA` builds of 24 keys as well -- sorted ids with the rank →
    /// slot table and without it on the own hash, both in a blocked arena, and sorted ids in a
    /// merged arena with fingerprints -- so a rank in front of a key, a rank inside a merged entry
    /// and an entry of the table each meet `n - 1`, `n` and `n + 1`. A header's fields sit behind its checksum, so
    /// each field of a `BMPA` header, the rank width and the flags among them, is set to each value
    /// with the checksum resealed.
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
        let mut overwrites =
            crate::blob::fuzz_overwrites(&blob, small.len(), Self::fuzz_load_and_query);
        // Keys of growing length build a blocked arena, where a rank is the byte in front of its
        // key; short keys a merged one, where it is a field of the entry. The layout is asserted,
        // since the build picks whichever is smaller.
        let blocked: Vec<String> = (0..24)
            .map(|i| "x".repeat(i + 1) + &i.to_string())
            .collect();
        let merged: Vec<String> = (0..24).map(|i| format!("k{i}")).collect();
        let ranked = PerfectHashOptions::new().with_sorted_ids(true);
        for (keys, options, layout) in [
            (&blocked, ranked, 0x11),
            (
                &blocked,
                ranked.with_key_lookup(false).with_hash(HashRevision::Own),
                0x11,
            ),
            (&merged, ranked.with_fingerprints(true), 0x13),
        ] {
            let built = Self::build_with_options(keys, options).expect("a build");
            assert_eq!(built.arena.tag() & 0x3f, layout, "{options:?}");
            let blob = built.to_bytes().expect("a blob");
            overwrites +=
                crate::blob::fuzz_overwrites(&blob, keys.len(), Self::fuzz_load_and_query);
            let (n, len) = (keys.len() as u64, blob.len() as u64);
            for (at, width) in [(4, 8), (12, 8), (20, 4), (24, 1), (25, 1), (26, 2)] {
                for v in [0, n - 1, n, n + 1, u64::MAX, len] {
                    let mut copy = blob.clone();
                    copy[at..at + width].copy_from_slice(&v.to_le_bytes()[..width]);
                    let check = crate::blob::hash_bytes(&copy[..CHECKED_VA]) as u32;
                    copy[CHECKED_VA..HEADER_VA].copy_from_slice(&check.to_le_bytes());
                    Self::fuzz_load_and_query(&copy);
                    overwrites += 1;
                }
            }
        }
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
        let (header, checked) = if magic == MAGIC_V9 {
            (HEADER_V5, CHECKED_V5)
        } else if magic == MAGIC_VA {
            (HEADER_VA, CHECKED_VA)
        } else {
            return Err(IndexError::Format("bad magic or truncated header"));
        };
        if bytes.len() < header {
            return Err(IndexError::Format("bad magic or truncated header"));
        }
        let check = u32::from_le_bytes(bytes[checked..header].try_into().unwrap());
        if check != crate::blob::hash_bytes(&bytes[..checked]) as u32 {
            return Err(IndexError::Format("header checksum mismatch"));
        }
        let side_len = u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as usize;
        let flags = if header == HEADER_VA { bytes[24] } else { 0 };
        if header == HEADER_VA {
            if flags & !(OWN_HASH | SORTED_IDS | KEY_LOOKUP) != 0 || bytes[26..28] != [0, 0] {
                return Err(IndexError::Format(
                    "perfect-hash: header names options this version does not know",
                ));
            }
            if flags & (OWN_HASH | SORTED_IDS) == 0 {
                return Err(IndexError::Format(
                    "perfect-hash: a BMPA header names neither the own hash nor sorted ids",
                ));
            }
            if flags & (SORTED_IDS | KEY_LOOKUP) == KEY_LOOKUP {
                return Err(IndexError::Format(
                    "perfect-hash: header names key lookup without sorted ids",
                ));
            }
        }
        // Owned loads verify the whole payload — one streaming pass over everything after the
        // header — so a flipped byte in the MPH region, the arena or the side table is rejected
        // here rather than surfacing as a wrong answer later.
        if verify {
            let stored = u64::from_le_bytes(bytes[checked - 8..checked].try_into().unwrap());
            if stored != crate::blob::hash_block(&bytes[header..]) {
                return Err(IndexError::Format("payload checksum mismatch"));
            }
        }
        let len_at = 12;
        let n64 = u64::from_le_bytes(bytes[4..12].try_into().unwrap());
        if n64 > u32::MAX as u64 {
            return Err(IndexError::Format(
                "perfect-hash: header claims more than u32::MAX keys",
            ));
        }
        let n = n64 as usize;
        let ranked = flags & SORTED_IDS != 0;
        if header == HEADER_VA && usize::from(bytes[25]) != if ranked { rank_bytes(n) } else { 0 } {
            return Err(IndexError::Format(
                "perfect-hash: rank width is not the one the key count needs",
            ));
        }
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
        let inverse_start = if flags & KEY_LOOKUP != 0 {
            inverse_len(n).and_then(|len| side_start.checked_sub(len))
        } else {
            Some(side_start)
        }
        .ok_or(IndexError::Format("perfect-hash: rank table out of range"))?;
        let mph_end = header
            .checked_add(mph_len)
            .filter(|&e| e <= inverse_start)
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
            blob.subslice(mph_end, inverse_start)
                .ok_or(IndexError::Format("arena range out of range"))?,
            ranked,
        )?;
        if arena.len() != n {
            return Err(IndexError::Format("mph / arena length mismatch"));
        }
        if flags != 0 {
            // What `run_lookup` bisects. The keys are not checked distinct: a blob that repeats one
            // answers one of its ids, which is all a crafted blob can be held to.
            side.sort_by(|a, b| {
                (a.0, arena.bytes_of(a.1 as usize)).cmp(&(b.0, arena.bytes_of(b.1 as usize)))
            });
        }
        let inverse = if flags & KEY_LOOKUP != 0 {
            blob.subslice(inverse_start, side_start)
        } else {
            None
        };
        Ok(Frame {
            n,
            mph: header..mph_end,
            arena,
            side,
            flags,
            inverse,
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
            flags,
            inverse,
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
        Ok(Self::of_parts(mph, arena, n, side, flags, inverse))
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
        w.write_all(self.inverse_bytes())?;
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
        Self::build_to_file_checked(path, source, || Ok(()), PerfectHashOptions::new())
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
        let options = PerfectHashOptions::new().with_fingerprints(true);
        Self::build_to_file_checked(path, source, || Ok(()), options)
    }

    /// [`build_to_file`](Self::build_to_file) as `options` say — the file
    /// [`build_with_options`](Self::build_with_options) and [`save`](Self::save) would have
    /// written, without holding the keys.
    ///
    /// With [`sorted_ids`](PerfectHashOptions::sorted_ids) the source must give its keys in
    /// strictly increasing byte order, and a key's id is its place in it: ranking keys this
    /// build never holds would take a sort on disk. A source out of order is refused with
    /// [`IndexError::Build`] after the first pass, before anything is written.
    ///
    /// ```
    /// # #[cfg(feature = "mmap")] {
    /// use lexindex::{HashRevision, PerfectHashIndex, PerfectHashOptions};
    ///
    /// let path = std::env::temp_dir().join(format!("fruit-{}.bmp", std::process::id()));
    /// let options = PerfectHashOptions::new()
    ///     .with_sorted_ids(true)
    ///     .with_hash(HashRevision::Own);
    /// let keys = ["apple", "fig", "pear"];
    /// PerfectHashIndex::build_to_file_with_options(&path, || keys, options)?;
    /// let idx = PerfectHashIndex::load(&path)?;
    /// assert_eq!(idx.id("fig"), Some(1));
    /// assert_eq!(idx.key(2), Some("pear"));
    /// # std::fs::remove_file(&path)?;
    /// # }
    /// # Ok::<(), lexindex::IndexError>(())
    /// ```
    #[cfg(feature = "mmap")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mmap")))]
    pub fn build_to_file_with_options<F, I, S>(
        path: impl AsRef<std::path::Path>,
        source: F,
        options: PerfectHashOptions,
    ) -> Result<usize, IndexError>
    where
        F: FnMut() -> I,
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::build_to_file_checked(path, source, || Ok(()), options)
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
        options: PerfectHashOptions,
    ) -> Result<usize, IndexError>
    where
        F: FnMut() -> I,
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        C: FnMut() -> Result<(), IndexError>,
    {
        Self::build_to_file_windowed(path, source, check, SPILL_WINDOW, options)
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
        options: PerfectHashOptions,
    ) -> Result<usize, IndexError>
    where
        F: FnMut() -> I,
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        C: FnMut() -> Result<(), IndexError>,
    {
        let flags = options.flags();
        let mut hashes: Vec<u64> = Vec::new();
        let mut lens: Vec<u32> = Vec::new();
        let mut fps: Option<Vec<u8>> = options.fingerprints.then(Vec::new);
        let mut digest = 0u64;
        let mut unsorted = false;
        let mut last: Option<Vec<u8>> = None;
        for item in source() {
            let key = item.as_ref();
            lens.push(u32::try_from(key.len()).map_err(|_| {
                IndexError::Build("perfect-hash: a key is longer than u32::MAX bytes")
            })?);
            if options.sorted_ids {
                let last = last.get_or_insert_with(Vec::new);
                unsorted |= !hashes.is_empty() && last.as_slice() >= key.as_bytes();
                last.clear();
                last.extend_from_slice(key.as_bytes());
            }
            let (hash, fingerprint) = pair_under(options.hash, key.as_bytes());
            hashes.push(hash);
            if let Some(fps) = &mut fps {
                fps.push(fingerprint as u8);
            }
            digest = fold_digest(digest, fingerprint);
        }
        check()?;
        if unsorted {
            return Err(IndexError::Build(
                "perfect-hash: sorted ids from a file build need the source in strictly \
                 increasing byte order",
            ));
        }
        let n = hashes.len();
        if n > u32::MAX as usize {
            return Err(IndexError::Build(
                "perfect-hash: more than u32::MAX keys; ids are u32",
            ));
        }
        if n == 0 {
            return Self::build_with(Vec::<&str>::new(), options)?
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
        let (arena_prefix, keys_len, tag, arena_tail) =
            StringArena::prefix_for_lengths(&len_by_slot, fp_by_slot.as_deref());
        drop(len_by_slot);
        drop(fp_by_slot);
        // Under sorted ids each key is behind its rank, and the source's order is the rank.
        let rank_w = if options.sorted_ids { rank_bytes(n) } else { 0 };
        let data_len = keys_len + rank_w * n;

        let mut side: Vec<(u64, u32)> = extras
            .iter()
            .enumerate()
            .map(|(j, &(h, _))| (h, (m + j) as u32))
            .collect();
        side.sort_unstable();
        let mph_buf = mph.to_bytes();
        drop(mph);

        let header_len = if flags == 0 { HEADER_V5 } else { HEADER_VA };
        let arena_start = header_len + mph_buf.len();
        let data_start = arena_start + arena_prefix.len();
        let arena_end = data_start + data_len + arena_tail.len();
        let inverse_end = if flags & KEY_LOOKUP != 0 {
            arena_end + inverse_len(n).expect("a table of u32 slots fits in memory")
        } else {
            arena_end
        };
        let total = inverse_end + side.len() * SIDE_ENTRY;
        crate::blob::write_atomically_with(path.as_ref(), |w| {
            let file: &mut std::fs::File = w.get_mut();
            file.set_len(total as u64)?;
            // SAFETY: the file was created exclusively by `write_atomically_with` under a name no
            // other process knows yet, and nothing else touches it until the rename below.
            let mut map = unsafe { memmap2::MmapMut::map_mut(&*file)? };
            map[header_len..arena_start].copy_from_slice(&mph_buf);
            map[arena_start..data_start].copy_from_slice(&arena_prefix);
            map[data_start + data_len..arena_end].copy_from_slice(&arena_tail);
            if flags & KEY_LOOKUP != 0 {
                // In rank order, so the table is written front to back.
                let slots = slot_of.iter().enumerate();
                fill_inverse(
                    &mut map[arena_end..inverse_end],
                    n,
                    slots.map(|(rank, &slot)| (slot as usize, rank as u32)),
                );
            }

            let layout = ArenaLayout {
                prefix: &arena_prefix,
                tail: &arena_tail,
                tag,
                data_start,
                data_len,
                rank_w,
                hash: options.hash,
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
                    map[span.start - rank_w..span.start]
                        .copy_from_slice(&(i as u32).to_le_bytes()[..rank_w]);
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
            if flags != 0 {
                // A run of keys sharing a hash, in key order, is what `run_lookup` bisects; the
                // tail slots follow the source's order, which need not be the keys'.
                side.sort_by(|a, b| {
                    let key = |slot: u32| &map[layout.span(slot as usize)];
                    (a.0, key(a.1)).cmp(&(b.0, key(b.1)))
                });
            }
            for (e, &(h, id)) in map[inverse_end..].chunks_exact_mut(SIDE_ENTRY).zip(&side) {
                e[..8].copy_from_slice(&h.to_le_bytes());
                e[8..].copy_from_slice(&id.to_le_bytes());
            }

            check()?;

            let mut payload = crate::blob::BlockHasher::new();
            payload.update(&map[header_len..]);
            let header = header_bytes(flags, n, mph_buf.len(), side.len(), payload.finish());
            map[..header_len].copy_from_slice(&header);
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
    let keys: Vec<String> = (0..idx.n)
        .map(|slot| idx.arena.get(slot).unwrap().to_owned())
        .collect();
    let data_len = keys.iter().map(String::len).sum();
    let hash = idx.options().hash;
    let fps: Option<Vec<u8>> = idx.has_fingerprints().then(|| {
        keys.iter()
            .map(|k| pair_under(hash, k.as_bytes()).1 as u8)
            .collect()
    });
    idx.arena = if idx.lookup.ranked() {
        let ranks: Vec<u32> = (0..idx.n).map(|s| idx.arena.rank_at(s).unwrap()).collect();
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        StringArena::build_exact_ranked(&keys, fps.as_deref(), &ranks)
    } else {
        StringArena::build_exact(&keys, keys.len(), data_len, fps.as_deref())
    };
    idx.to_bytes().unwrap()
}

#[cfg(all(test, feature = "mmap"))]
mod stream_build_tests {
    use super::*;
    use crate::hash::hash_key;

    fn fp(fingerprints: bool) -> PerfectHashOptions {
        PerfectHashOptions::new().with_fingerprints(fingerprints)
    }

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
        PerfectHashIndex::build_to_file_windowed(&spilled, || keys.iter(), || Ok(()), 64, fp(true))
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
        PerfectHashIndex::build_to_file_windowed(
            &spilled,
            || keys.iter(),
            || Ok(()),
            64,
            fp(false),
        )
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
            rank_w: 0,
            hash: HashRevision::Shared,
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
            rank_w: 0,
            hash: HashRevision::Shared,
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
        let n = PerfectHashIndex::build_to_file_windowed(
            &narrow,
            || keys.iter(),
            || Ok(()),
            64,
            fp(false),
        )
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
        PerfectHashIndex::build_to_file_windowed(&path, || keys.iter(), || Ok(()), 512, fp(false))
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
                fp(false),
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
            fp(false),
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
            fp(false),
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
        PerfectHashIndex::build_to_file_windowed(&path, || keys.iter(), || Ok(()), 16, fp(false))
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
            fp(false),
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
            let first = PerfectHashIndex::build_with(
                &keys,
                PerfectHashOptions::new().with_fingerprints(fingerprints),
            )
            .unwrap();
            assert_eq!(split_tag(&first), 0x13, "numbers merge");
            let blob = first.to_bytes().unwrap();
            let again = PerfectHashIndex::build_with(
                &keys,
                PerfectHashOptions::new().with_fingerprints(fingerprints),
            )
            .unwrap();
            assert!(again.to_bytes().unwrap() == blob);
            std::thread::scope(|scope| {
                let builds: Vec<_> = (0..4)
                    .map(|_| {
                        scope.spawn(|| {
                            PerfectHashIndex::build_with(
                                &keys,
                                PerfectHashOptions::new().with_fingerprints(fingerprints),
                            )
                        })
                    })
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
                let idx = PerfectHashIndex::build_with(
                    &keys,
                    PerfectHashOptions::new().with_fingerprints(fingerprints),
                )
                .unwrap();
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

#[cfg(test)]
mod revision_tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Keys to 16 bytes and past 32, an empty one and some outside ASCII, so both paths of the own
    /// hash run and a merged arena can win against a blocked one.
    fn sample_keys() -> Vec<String> {
        let mut keys: Vec<String> = (0..3_000u32)
            .map(|i| match i % 4 {
                0 => format!("k{i}"),
                1 => format!("a-key-past-sixteen-bytes-{i:05}"),
                2 => format!("{}{i}", "long/".repeat(1 + (i % 9) as usize)),
                _ => format!("é{i:x}"),
            })
            .collect();
        keys.push(String::new());
        keys
    }

    fn options_of(bits: u8) -> PerfectHashOptions {
        let hash = if bits & 8 != 0 {
            HashRevision::Own
        } else {
            HashRevision::Shared
        };
        PerfectHashOptions::new()
            .with_sorted_ids(bits & 1 != 0)
            .with_key_lookup(bits & 2 != 0)
            .with_fingerprints(bits & 4 != 0)
            .with_hash(hash)
    }

    /// What `options` promise over `sorted`, the distinct keys in order: ranks under sorted ids,
    /// a permutation otherwise; `key` inverting `id` wherever the index keeps the way back.
    fn assert_answers(idx: &PerfectHashIndex, options: PerfectHashOptions, sorted: &[&str]) {
        assert_eq!(idx.len(), sorted.len());
        let mut seen = vec![false; sorted.len()];
        for (rank, key) in sorted.iter().enumerate() {
            let id = idx
                .id(key)
                .unwrap_or_else(|| panic!("{key:?} missing under {options:?}"));
            if options.sorted_ids {
                assert_eq!(id as usize, rank, "{key:?} under {options:?}");
            }
            assert!(!std::mem::replace(&mut seen[id as usize], true));
            assert_eq!(idx.id_unchecked(key), id);
            let back = if options.sorted_ids && !options.key_lookup {
                None
            } else {
                Some(*key)
            };
            assert_eq!(idx.key(id), back);
        }
        assert_eq!(idx.key(sorted.len() as u32), None);
        let strangers: Vec<String> = sorted.iter().map(|k| format!("{k}\u{1}")).collect();
        for s in &strangers {
            assert_eq!(idx.id(s), None);
            assert!((idx.id_unchecked(s) as usize) < sorted.len().max(1));
        }
        let batch: Vec<&str> = sorted
            .iter()
            .copied()
            .chain(strangers.iter().map(String::as_str))
            .collect();
        let singly: Vec<Option<u32>> = batch.iter().map(|k| idx.id(k)).collect();
        assert_eq!(idx.ids_of(&batch), singly);
    }

    #[test]
    fn every_choice_of_options_answers_and_round_trips() {
        let keys = sample_keys();
        let sorted: Vec<&str> = keys
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut merged_ranked = false;
        for bits in 0..16 {
            let options = options_of(bits);
            let idx = PerfectHashIndex::build_with_options(&keys, options).unwrap();
            let reported = if options.sorted_ids {
                options
            } else {
                options.with_key_lookup(true)
            };
            assert_eq!(idx.options(), reported);
            merged_ranked |= options.sorted_ids && split_tag(&idx) == 0x13;
            let blob = idx.to_bytes().unwrap();
            let magic: &[u8] = if options.flags() == 0 {
                b"BMP9"
            } else {
                b"BMPA"
            };
            assert_eq!(&blob[..4], magic);
            assert_eq!(blob.len(), idx.serialized_len().unwrap());
            assert_answers(&idx, options, &sorted);
            for verify in [true, false] {
                let back =
                    PerfectHashIndex::from_shared(SharedBytes::copy_of(&blob), verify).unwrap();
                assert_eq!(back.options(), reported);
                assert_answers(&back, options, &sorted);
                assert_eq!(back.to_bytes().unwrap(), blob);
            }
            let again = PerfectHashIndex::build_with_options(keys.iter().rev(), options).unwrap();
            assert_eq!(again.to_bytes().unwrap(), blob);
        }
        assert!(merged_ranked, "no build with sorted ids merged its keys");
        let plain = PerfectHashIndex::build(&keys).unwrap().to_bytes().unwrap();
        let options = PerfectHashOptions::new();
        let built = PerfectHashIndex::build_with_options(&keys, options).unwrap();
        assert_eq!(built.to_bytes().unwrap(), plain);
    }

    #[test]
    fn sorted_ids_are_the_ranks_of_a_btree_set() {
        use proptest::prelude::*;
        let keys = prop::collection::vec("[ab]{0,3}|[a-z]{17,40}|é{0,9}", 0..120);
        // The zero-factor family shares the own hash: under it these keys are one run.
        let run = prop::collection::vec("[a-z0-9]{8}", 0..24);
        let config = proptest::test_runner::Config::with_cases(48);
        let mut runner = proptest::test_runner::TestRunner::new(config);
        runner
            .run(&(keys, run, 0..16u8), |(mut keys, run, bits)| {
                keys.extend(run.iter().map(|free| crate::hash::zero_factor_key(free)));
                let options = options_of(bits);
                let idx = PerfectHashIndex::build_with_options(&keys, options).unwrap();
                let oracle: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
                let sorted: Vec<&str> = oracle.iter().copied().collect();
                assert_answers(&idx, options, &sorted);
                let blob = idx.to_bytes().unwrap();
                assert_answers(
                    &PerfectHashIndex::from_bytes(&blob).unwrap(),
                    options,
                    &sorted,
                );
                Ok(())
            })
            .unwrap();
    }

    /// Ten thousand keys of the zero-factor family share all 128 bits of the own hash: one slot,
    /// a run of 9 999 beside it. Every key is answered, and no lookup — hit or miss — compares
    /// more than ⌈log₂ 10 000⌉ = 14 keys of the run, plus the one at the slot.
    #[test]
    fn ten_thousand_keys_sharing_the_own_hash_are_found_by_bisection() {
        let keys: Vec<String> = (0..10_000)
            .map(|i| crate::hash::zero_factor_key(&format!("{i:08}")))
            .collect();
        let shared = own_hash_pair_bytes(keys[0].as_bytes());
        assert!(
            keys.iter()
                .all(|k| own_hash_pair_bytes(k.as_bytes()) == shared)
        );
        let bound = (usize::BITS - (keys.len() - 1).leading_zeros()) as usize;
        assert_eq!(bound, 14);
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        let strangers: Vec<String> = (10_000..10_200)
            .map(|i| crate::hash::zero_factor_key(&format!("{i:08}")))
            .collect();
        for bits in [8, 9, 11, 13, 15] {
            let options = options_of(bits);
            let idx = PerfectHashIndex::build_with_options(&keys, options).unwrap();
            assert_eq!(idx.side.len(), keys.len() - 1);
            let compares = |key: &str| {
                RUN_COMPARES.with(|c| c.set(0));
                let id = idx.id(key);
                (id, RUN_COMPARES.with(std::cell::Cell::get))
            };
            let mut worst = 0;
            for (rank, key) in sorted.iter().enumerate() {
                let (id, n) = compares(key);
                let id = id.unwrap();
                worst = worst.max(n);
                if options.sorted_ids {
                    assert_eq!(id as usize, rank);
                }
                if options.key_lookup || !options.sorted_ids {
                    assert_eq!(idx.key(id), Some(key.as_str()));
                }
            }
            for key in &strangers {
                let (id, n) = compares(key);
                assert_eq!(id, None);
                worst = worst.max(n);
            }
            assert!(worst <= bound, "{worst} compares under {options:?}");
        }
    }

    /// Each field of a `BMPA` header out of its grammar, behind a valid header checksum so the
    /// field is what is refused; every truncation too.
    #[test]
    fn a_bmpa_header_outside_its_grammar_is_refused() {
        let options = options_of(1 | 2 | 8);
        let good = PerfectHashIndex::build_with_options(["alpha", "beta", "gamma"], options)
            .unwrap()
            .to_bytes()
            .unwrap();
        let reseal = |mut blob: Vec<u8>| {
            let check = crate::blob::hash_bytes(&blob[..CHECKED_VA]) as u32;
            blob[CHECKED_VA..HEADER_VA].copy_from_slice(&check.to_le_bytes());
            blob
        };
        assert_eq!(reseal(good.clone()), good);
        let cases = [
            (24, 0x08 | OWN_HASH, "an unknown flag"),
            (24, KEY_LOOKUP, "neither the own hash nor sorted ids"),
            (24, OWN_HASH | KEY_LOOKUP, "key lookup without sorted ids"),
            (25, 2, "a rank width n does not need"),
            (26, 1, "a reserved byte"),
            (27, 1, "a reserved byte"),
        ];
        for (at, value, what) in cases {
            let mut bad = good.clone();
            bad[at] = value;
            let bad = reseal(bad);
            for verify in [true, false] {
                let parsed = PerfectHashIndex::from_shared(SharedBytes::copy_of(&bad), verify);
                assert!(parsed.is_err(), "{what} was accepted");
            }
        }
        for verify in [true, false] {
            for k in 0..good.len() {
                let cut = SharedBytes::from_owned(good[..k].to_vec());
                assert!(
                    PerfectHashIndex::parse_frame(&cut, verify).is_err(),
                    "cut to {k}"
                );
            }
        }
        for at in 0..HEADER_VA {
            let mut bad = good.clone();
            bad[at] ^= 0x40;
            assert!(
                PerfectHashIndex::from_bytes(&bad).is_err(),
                "header byte {at}"
            );
        }
    }

    /// A mapped load checks no payload, so every byte past the header is flipped and loaded that
    /// way: whatever loads answers ids below `n` and never reads outside a section. Over a key set
    /// that keeps the blocked layout and one that merges, since each reads its rank its own way.
    #[test]
    fn a_crafted_bmpa_blob_never_answers_past_n() {
        let blocked: Vec<String> = (0..200).map(|i| format!("key-{i:04}")).collect();
        let merged: Vec<String> = (0..200).map(|i| (i * 7).to_string()).collect();
        for (keys, bits, layout) in [
            (&blocked, 1 | 2 | 8, 0x11),
            (&blocked, 1 | 2 | 4, 0x11),
            (&blocked, 1 | 8, 0x11),
            (&blocked, 8 | 4, 0x11),
            (&merged, 1 | 2 | 8, 0x13),
            (&merged, 1 | 4, 0x13),
        ] {
            let n = keys.len();
            let built = PerfectHashIndex::build_with_options(keys, options_of(bits)).unwrap();
            assert_eq!(built.arena.tag() & 0x3f, layout, "{bits}");
            let blob = built.to_bytes().unwrap();
            for at in HEADER_VA..blob.len() {
                for flip in [0x01, 0xff] {
                    let mut bad = blob.clone();
                    bad[at] ^= flip;
                    let Ok(idx) = PerfectHashIndex::from_shared(SharedBytes::copy_of(&bad), false)
                    else {
                        continue;
                    };
                    for key in keys.iter().step_by(9) {
                        assert!(idx.id(key).is_none_or(|id| (id as usize) < n));
                        assert!((idx.id_unchecked(key) as usize) < n);
                    }
                    for id in [0, n as u32 / 2, n as u32 - 1, n as u32] {
                        let _ = idx.key(id);
                    }
                    let ids = idx.ids_of(&keys[..20]);
                    assert!(ids.iter().flatten().all(|&id| (id as usize) < n));
                }
            }
        }
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn build_to_file_with_options_writes_what_the_in_memory_build_answers() {
        let keys = sample_keys();
        let sorted: Vec<&str> = keys
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let dir = std::env::temp_dir().join(format!("lexindex_bmpa_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for bits in 0..16 {
            let options = options_of(bits);
            let path = dir.join(format!("{bits}.bmp"));
            for window in [SPILL_WINDOW, 64] {
                PerfectHashIndex::build_to_file_windowed(
                    &path,
                    || sorted.iter(),
                    || Ok(()),
                    window,
                    options,
                )
                .unwrap();
                let streamed = PerfectHashIndex::load(&path).unwrap();
                assert_answers(&streamed, options, &sorted);
                let mut built = PerfectHashIndex::build_with_options(&keys, options).unwrap();
                if split_tag(&built) != split_tag(&streamed) {
                    built = PerfectHashIndex::from_bytes(&blocked_blob(built)).unwrap();
                }
                assert_eq!(std::fs::read(&path).unwrap(), built.to_bytes().unwrap());
            }
            if options.sorted_ids {
                let unsorted = || sorted.iter().rev();
                let err = PerfectHashIndex::build_to_file_with_options(&path, unsorted, options);
                assert!(matches!(err, Err(IndexError::Build(_))));
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
