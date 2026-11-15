//! Compact `slot → &str` storage: a contiguous data region plus an offset structure, so a key is a
//! slice of that region. Backs [`PerfectHashIndex`](crate::PerfectHashIndex), whose `id()` hot path
//! needs the stored key (zero-copy `&str`) to verify membership exactly. (`StringIndex` stores no
//! keys — it reconstructs them from the FST by a rank-walk — and `CompactHashIndex` stores only
//! fingerprints.) It views a [`SharedBytes`], so a memory-mapped load borrows it without copying.
//!
//! # Offset encoding
//!
//! Five encodings, chosen per arena at build time and named by the tag byte in the header. The two
//! flat ones are a table of `n + 1` absolute offsets. The two blocked ones cut the slots into
//! fixed-size runs and give each run a base plus a row of *cumulative* one- or two-byte offsets, so
//! a key is `data[base + off[k] .. base + off[k + 1]]` — two adjacent reads out of a header that is
//! one cache line wide. The merged one stores the keys as one superstring and each slot as a
//! packed `(start, length)`.
//!
//! | tag | block header | slots/block | bytes/key |
//! |---|---|---|---|
//! | `0x11` | `[base u32][off u8 × 17]` | 16 | 1.31 |
//! | `0x12` | `[base u32][off u16 × 257]` | 256 | 2.02 |
//! | `0x31` | `[base u64][off u8 × 17]` | 16 | 1.56 |
//! | `0x32` | `[base u64][off u16 × 257]` | 256 | 2.04 |
//! | `4` | — | — | 4 |
//! | `8` | — | — | 8 |
//! | `0x13` | `[min_len u32][len_bits u8][start_bits u8][data_len u64]`, then one entry per slot | — | `(start_bits + len_bits) / 8` |
//!
//! **Merged** (`0x13`, since 5.0). The four layouts above store every key whole, in slot order.
//! This one stores a greedy shortest common superstring of the keys ([`crate::superstring`]): a key
//! that occurs inside another costs no bytes, and two keys where one ends as the other begins
//! share the overlap. An entry is wider than a blocked layout's share of its header — 23 to 32
//! bits on the benchmark corpora, against 10.5 for `0x11` and 16.2 for `0x12` — so the layout
//! pays only where the keys overlap enough: on the 479 823-word dictionary the arena goes 10.64 →
//! 9.01 bytes per key, while URLs, domains and paths would grow and keep the blocked layout.
//! `PerfectHashIndex::build` prices it beside the blocked layout and keeps the smaller, a tie to
//! the blocked one, so no key set grows. A key is still a slice of the data, so `key(id)` stays a
//! zero-copy `&str` and membership one comparison; every slice starts on a character boundary,
//! because a byte-wise occurrence of one UTF-8 string in another can start nowhere else. The keys
//! overlap, so the two ends of the data say nothing about the entries between them; the header
//! names the data's length instead, which a load checks, and each entry is checked where it is
//! read, as under every other layout: inside the data, and validated before it is a `&str`.
//!
//! Bit `0x80` of the tag marks the same four layouts with one fingerprint byte per slot behind
//! the offsets — after a block's fencepost, or after a flat table — so `0x91` is
//! `[base u32][off u8 × 17][fp u8 × 16]`, 37 bytes a block. `PerfectHashIndex` asks for it when
//! built with fingerprints: a probe whose fingerprint does not match the slot's stops at the block
//! and never reads the key — the second cache miss of a lookup, which a workload of mostly-absent
//! keys otherwise pays for nothing. (A merged arena holds them in a row of their own, ahead of its
//! entries.) Behind the offsets rather than beside them so a member's
//! address path — the base and two offsets — is the plain layout's, byte for byte: interleaving
//! pushed the offset pair up to 36 bytes from the base instead of 20, one more line split in
//! four, and cost a member probe 6 ns against 3 for this layout.
//!
//! The build is optimistic: it lays out `0x11` and re-lays only when the lengths need more. A block
//! whose keys outgrow its offset width — sixteen of them past 255 bytes — no longer widens the
//! whole arena: bit `0x40` of the tag marks an arena with an *overflow table* behind its data, and
//! such a block keeps its place and stride, stores all ones in its first offset (zero in every
//! other block) with an index after it, and its real offsets sit in the table as base-wide words.
//! One 10 kB key among a million short ones costs 68 bytes and one more read on its own block;
//! before 2.0 it cost the arena 0.7 bytes per key, or 2.7 past 64 KiB. The layout is the cheapest
//! by the lengths once `0x11` does not fit as it is: 256-slot blocks when enough 16-key runs
//! overflow, the flat table only for a handful of keys none of which any block holds. Past 4 GiB
//! of data the bases widen to `u64` instead — bit `0x20` of the tag — and the offsets stay
//! blocked: 1.56 bytes per key where the flat `u64` table, the only encoding for that size before
//! 2.0, cost 8.
//!
//! This is the second narrowing of the same table, and both were worth what they cost. Before
//! 0.5.0 every offset was 8 bytes: on the 479 823-word dictionary that was 8.0 of
//! `PerfectHashIndex`'s 17.6 bytes per key, to address a 4.9 MB arena. Choosing 4 or 8 per arena
//! took the whole index to 13.62 bytes per key; the blocked layouts take it to **10.88**.
//!
//! Reading did not get slower for it. Alternated against the flat arena with
//! `CompactHashIndex::id_unchecked` — same key hash, no arena — as the control, `id` measured
//! **182 ns against 216** and `key` **38 against 52**, because 1.3 MB less index stays resident.
//! Only the batched `ids_of` had to be paid for, and only through the prefetch: see
//! [`prefetch_offsets`](StringArena::prefetch_offsets). Probes are shuffled in every measurement
//! here — a strided probe is learned by the L2 prefetcher and reverses layout rankings, which is
//! how the first version of `local/arenalayout` chose the wrong candidate.

use crate::IndexError;
use crate::blob::SharedBytes;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// Byte width of a flat offset in an arena small enough for 32-bit offsets, and in one that is not.
/// Both double as their own tag byte, which is what they were before the blocked layouts existed.
const NARROW: usize = 4;
const WIDE: usize = 8;
/// Blocked layouts: 16 slots with one-byte cumulative offsets, 256 with two-byte ones.
const BLOCK_U8: u8 = 0x11;
const BLOCK_U16: u8 = 0x12;
const B_U8: usize = 16;
const B_U16: usize = 256;
/// Set on a blocked tag whose bases are `u64`: `0x31` is `0x11` past 4 GiB of data. Never on a
/// flat tag — the flat `u64` table is its own encoding, `8`.
const WIDE_BASE: u8 = 0x20;
/// The data length past which a `u32` base can no longer reach every block.
const NARROW_LIMIT: usize = u32::MAX as usize;
/// Set on a tag that stores a fingerprint byte per slot behind the offsets: `0x91` is the `0x11`
/// layout with fingerprints. The offsets keep their geometry; a block, or the flat table, grows
/// by one byte per slot at its end.
const FP: u8 = 0x80;
/// Set on a blocked tag whose arena ends in an overflow table — `[entries][len u64]` behind the
/// data, one entry of `slots + 1` base-wide cumulative offsets per block whose keys did not fit
/// the block's offset width. Such a block keeps its place and stride; its first offset, zero in
/// every other block, is all ones, and the entry's index follows it, base-wide. Never on a flat
/// tag.
const OVERFLOW: u8 = 0x40;
/// `[overflow_len: u64]`, the last bytes of an arena whose tag carries [`OVERFLOW`].
const TRAILER: usize = 8;
/// `[n_off: u64][tag: u8]`.
const HEADER: usize = 9;
/// The keys as one superstring ([`crate::superstring`]), each slot a packed entry —
/// `length − min_len`, then where it starts — `width` bits, least significant first, behind
/// `[min_len u32][len_bits u8][start_bits u8][data_len u64]` and, under [`FP`], a row of one
/// fingerprint a slot: apart from the entries, so that the table an absent key reads is one byte a
/// key, not the entries' three to four. A length
/// past what the
/// field holds is all ones in it and sits in an overflow table of `[slot u32][len u32]` behind the
/// data, sorted by slot, under [`OVERFLOW`]. Never with [`WIDE_BASE`]: the header names the start's
/// width.
const MERGED: u8 = 0x13;
/// `[min_len u32][len_bits u8][start_bits u8][data_len u64]`, behind a merged arena's tag. The data's
/// length is the one thing about it a load can check without reading every entry: it is what
/// refuses a truncated blob.
const PARAMS: usize = 14;
/// Zero bytes behind the packed entries, so that the eight-byte read of the last one stays in them.
const PAD: usize = 7;
/// The widest entry one unaligned eight-byte read holds at any bit offset.
const MAX_WIDTH: u32 = 57;
/// One entry of a merged arena's overflow table: `[slot u32][len u32]`.
const SLOT_LEN: usize = 8;

/// A contiguous arena of UTF-8 strings addressable by index, viewing a shared byte source.
#[derive(Clone, Debug)]
pub(crate) struct StringArena {
    blob: SharedBytes, // [n_off: u64][tag: u8][offset structure][data][overflow table][trailer]
    n: usize,          // number of strings == n_off - 1
    data_start: usize, // HEADER + the offset structure's length
    data_end: usize,   // where the data stops: the overflow table's start, or the blob's end
    data_len: usize,   // data_end - data_start: every span is held to it where it is read
    overflow_end: usize, // where the overflow table stops: before its trailer, or the blob's end
    plain: u8, // the tag without `OVERFLOW`, which only a block's marker or a merged escape reads
    tag: u8, // NARROW, WIDE, BLOCK_U8 or BLOCK_U16 (those two also `| WIDE_BASE`, `| OVERFLOW`), any `| FP`
    packed: Packed, // a merged arena's entry geometry; unused by every other layout
    ranked: bool, // every slot stores its key's rank: see [`rank_bits`]
    rank_w: usize, // a ranked arena's rank bytes before each key; 0 when unranked or merged
    rank_shift: u32, // `32 - 8 * rank_w`: the rank is the top of the word that ends at the key
    // Where slot 0's key starts, `data_start + rank_w`, and the bytes the keys take,
    // `data_len - rank_w * n`: a blocked span within `keys_len` is inside the data with its ranks.
    // `data_start` and `data_len` when unranked.
    rank_base: usize,
    keys_len: usize,
}

/// The bits a rank of `n` keys takes, the fewest that hold `n - 1` and one at least: a ranked
/// arena's merged entries carry a field this wide, the inverse table of a ranked
/// `PerfectHashIndex` entries this wide.
///
/// A ranked arena stores beside each key its rank, the key's position among the keys in byte
/// order. Under every layout but the merged one the rank is [`rank_bytes`] little-endian bytes in
/// front of the key's own, so that the compare a lookup makes fetches the line it is on; the
/// offsets still count the keys' bytes alone, and slot `i`'s key starts `rank_bytes · (i + 1)` past
/// where they say. A merged entry holds it above its start, `field | start << len_bits | rank <<
/// (len_bits + start_bits)`. Nothing in the arena says it is ranked: the index around it does.
pub(crate) fn rank_bits(n: usize) -> u32 {
    u64::BITS - (n.max(2) as u64 - 1).leading_zeros()
}

/// The whole bytes [`rank_bits`] fills, one to four.
pub(crate) fn rank_bytes(n: usize) -> usize {
    rank_bits(n).div_ceil(8) as usize
}

/// What a merged arena's header says about its entries.
#[derive(Clone, Copy, Debug, Default)]
struct Packed {
    width: u32,
    len_bits: u32,
    min_len: u32,
    /// The entry's `width` low bits, and its length field's: worked out once at the load, since a
    /// `1 << width` on every read is instructions a lookup at the reorder buffer's width cannot
    /// spare (see [`entry_of`]).
    mask: u64,
    field_mask: u64,
    /// The field value that sends a length to the overflow table; `u64::MAX`, which no field
    /// holds, when the field has no bits and every key is `min_len` long.
    escape: u64,
    /// A ranked arena's: the start field's mask, and the shift that leaves the rank.
    start_mask: u64,
    rank_shift: u32,
}

/// Whether every byte is below 0x80, by words that overlap at the end: no walk over the last bytes,
/// so a stream of keys of one length class costs no branch miss and a longer key costs one, at the
/// exit of the loop. `slice::is_ascii` on x86-64 walks everything past its last 64-byte chunk a byte
/// at a time, which on a 125-byte path is more instructions than the UTF-8 validator it replaced.
#[inline(always)]
fn all_ascii(b: &[u8]) -> bool {
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let n = b.len();
    let word = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    let half = |i: usize| u64::from(u32::from_le_bytes(b[i..i + 4].try_into().unwrap()));
    let any = if n >= 16 {
        b.chunks_exact(16)
            .fold(word(n - 16) | word(n - 8), |any, c| {
                let (lo, hi) = c.split_at(8);
                any | u64::from_le_bytes(lo.try_into().unwrap())
                    | u64::from_le_bytes(hi.try_into().unwrap())
            })
    } else if n >= 8 {
        word(0) | word(n - 8)
    } else if n >= 4 {
        half(0) | half(n - 4)
    } else if n > 0 {
        u64::from(b[0] | b[n / 2] | b[n - 1])
    } else {
        0
    };
    any & HIGH == 0
}

impl StringArena {
    /// Build from strings in index order (`items[i]` becomes key `i`), deriving the count and the
    /// total byte length from a first pass over the iterator — hence the `Clone` bound.
    ///
    /// Knowing both totals up front is what lets the arena be assembled in one exactly-sized buffer
    /// with the data written straight into it. Collecting the data and the offsets separately and
    /// concatenating them afterwards, as this did before 0.10, held two copies of the whole corpus
    /// alive across the concatenation — on a 2 M-key
    /// [`PerfectHashIndex`](crate::PerfectHashIndex) build that was 36 MB of the peak.
    ///
    /// A blocked layout cannot write its header as the data lands — a block's offsets are only
    /// final once the block is — so the lengths are held in a transient `Vec<u32>` and the header
    /// is filled from it at the end. That is 4 bytes per key alive during the build, and the
    /// build's peak did not rise with it: 55.1 MB against 56.3 for the flat arena on the
    /// dictionary, three runs each.
    ///
    /// A caller that already knows the totals should use [`build_exact`](Self::build_exact): the
    /// first pass looks cheap (it reads string *lengths*, never their bytes) but it follows the
    /// caller's permutation, so it is one cache miss per key.
    #[cfg(test)]
    pub(crate) fn build<I, S>(items: I) -> Self
    where
        I: IntoIterator<Item = S>,
        I::IntoIter: Clone,
        S: AsRef<str>,
    {
        let items = items.into_iter();
        let (n, data_len) = Self::totals(items.clone());
        Self::assemble(items, n, data_len, None, NARROW_LIMIT, None)
            .expect("totals came from the iterator itself")
    }

    fn totals<I, S>(items: I) -> (usize, usize)
    where
        I: Iterator<Item = S>,
        S: AsRef<str>,
    {
        items.fold((0usize, 0usize), |(n, len), s| {
            (n + 1, len + s.as_ref().len())
        })
    }

    /// [`build`](Self::build) for a caller that already knows how many strings there are and how
    /// many bytes they hold. `PerfectHashIndex` does: both fall out of the hashing pass it runs
    /// anyway, so handing them over removes a whole permuted walk over the keys.
    ///
    /// `fps` are the fingerprints to store, one per string in the same order, or `None` for a
    /// layout without them — see [`FP`].
    ///
    /// The totals are a shortcut, not a promise the arena relies on. If they turn out not to match
    /// what the iterator yields, the assembly is discarded and redone from totals the iterator
    /// itself supplies — a wrong hint costs time, never a malformed arena.
    pub(crate) fn build_exact<I, S>(items: I, n: usize, data_len: usize, fps: Option<&[u8]>) -> Self
    where
        I: IntoIterator<Item = S>,
        I::IntoIter: Clone,
        S: AsRef<str>,
    {
        Self::build_exact_limited(items, n, data_len, fps, NARROW_LIMIT)
    }

    /// [`build_exact`](Self::build_exact) with each key's rank in front of it: the blocked arena a
    /// streamed build of sorted ids writes.
    #[cfg(test)]
    pub(crate) fn build_exact_ranked(keys: &[&str], fps: Option<&[u8]>, ranks: &[u32]) -> Self {
        let data_len = keys.iter().map(|k| k.len()).sum();
        let items = keys.iter();
        Self::assemble(items, keys.len(), data_len, fps, NARROW_LIMIT, Some(ranks))
            .expect("one fingerprint and one rank a key")
    }

    /// [`build_exact`](Self::build_exact) with the data length past which bases are `u64`
    /// injected, so a test reaches the layouts a 4 GiB arena takes with a 40-byte one.
    pub(crate) fn build_exact_limited<I, S>(
        items: I,
        n: usize,
        data_len: usize,
        fps: Option<&[u8]>,
        limit: usize,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        I::IntoIter: Clone,
        S: AsRef<str>,
    {
        let items = items.into_iter();
        match Self::assemble(items.clone(), n, data_len, fps, limit, None) {
            Some(arena) => arena,
            None => {
                let (n, data_len) = Self::totals(items.clone());
                Self::assemble(items, n, data_len, fps, limit, None).expect(
                    "totals came from the iterator itself, one fingerprint per string, no key \
                     past u32::MAX bytes",
                )
            }
        }
    }

    /// The arena of `keys` — sorted, distinct — in the slot order `order`, a permutation of their
    /// indices, in whichever layout is the smaller: [`build_exact`](Self::build_exact)'s, or the
    /// keys merged into one superstring under [`MERGED`]. A tie keeps the blocked layout, which
    /// every reader since 2.0 knows. `data_len` is the keys' total length, as for `build_exact`.
    ///
    /// The superstring is computed to be priced, so a build that keeps the blocked layout has
    /// still paid for it — see [`crate::superstring`] for what that costs — unless
    /// [`merge_cannot_win`] says so from a sample first. It is gone before the blocked arena is
    /// laid out.
    ///
    /// `ranked` stores each key's rank beside it ([`rank_bits`]): its index in `keys`, which are
    /// sorted.
    pub(crate) fn build_cheapest<S: AsRef<str>>(
        keys: &[S],
        order: &[u32],
        data_len: usize,
        fps: Option<&[u8]>,
        ranked: bool,
    ) -> Self {
        let in_order = || order.iter().map(|&k| keys[k as usize].as_ref());
        let lens: Option<Vec<u32>> = in_order().map(|k| u32::try_from(k.len()).ok()).collect();
        let ranks = ranked.then_some(order);
        if let Some(lens) = lens {
            let rank_data = if ranked { rank_bytes(order.len()) } else { 0 } * order.len();
            let blocked = blocked_len(&lens, data_len, fps.is_some(), NARROW_LIMIT)
                .and_then(|b| b.checked_add(rank_data));
            let rank_field = if ranked { rank_bits(order.len()) } else { 0 };
            let hopeless = blocked.is_some_and(|blocked| {
                merge_cannot_win(
                    keys,
                    order,
                    &lens,
                    data_len,
                    fps.is_some(),
                    rank_field,
                    blocked,
                )
            });
            if !hopeless {
                if let Some(merged) = Self::merged(keys, order, &lens, fps, blocked, ranks) {
                    return merged;
                }
            }
        }
        Self::assemble(in_order(), order.len(), data_len, fps, NARROW_LIMIT, ranks).expect(
            "totals came from the keys themselves, one fingerprint per string, no key past \
             u32::MAX bytes",
        )
    }

    /// The merged arena, if it comes out smaller than `beat` bytes; ranked when `ranks` gives the
    /// rank of each slot.
    fn merged<S: AsRef<str>>(
        keys: &[S],
        order: &[u32],
        lens: &[u32],
        fps: Option<&[u8]>,
        beat: Option<usize>,
        ranks: Option<&[u32]>,
    ) -> Option<Self> {
        if fps.is_some_and(|f| f.len() != order.len()) {
            return None;
        }
        let crate::superstring::Superstring { data, starts } =
            crate::superstring::merge(keys, order)?;
        let spans: Vec<(u64, u32)> = order
            .iter()
            .zip(lens)
            .map(|(&k, &len)| (starts[k as usize], len))
            .collect();
        drop(starts);
        let rank_field = if ranks.is_some() {
            rank_bits(order.len())
        } else {
            0
        };
        let shape = MergedShape::of(&spans, data.len(), fps.is_some(), rank_field)?;
        if beat.is_some_and(|beat| shape.bytes >= beat) {
            return None;
        }
        let blob = lay_out_merged(data, &spans, fps, ranks, &shape);
        Some(
            Self::from_shared(SharedBytes::from_owned(blob), ranks.is_some())
                .expect("freshly built arena is valid"),
        )
    }

    /// Write the whole arena into one buffer sized for `n` strings holding `data_len` bytes.
    /// `None` if the iterator disagrees with either total, `fps` or `ranks` is not one per string,
    /// or a key is longer than `u32::MAX` bytes — the caller decides what to do about it.
    fn assemble<I, S>(
        items: I,
        n: usize,
        data_len: usize,
        fps: Option<&[u8]>,
        limit: usize,
        ranks: Option<&[u32]>,
    ) -> Option<Self>
    where
        I: Iterator<Item = S>,
        S: AsRef<str>,
    {
        if fps.is_some_and(|f| f.len() != n) || ranks.is_some_and(|r| r.len() != n) {
            return None;
        }
        let blob = Self::lay_out_blocked(items, n, data_len, fps, limit, ranks)?;
        Some(
            Self::from_shared(SharedBytes::from_owned(blob), ranks.is_some())
                .expect("freshly built arena is valid"),
        )
    }

    /// Stream the data behind a header sized for `0x11` — or for `0x31` when the caller's total
    /// already says the data passes `limit`, so the common wide case moves nothing — then choose
    /// the encoding the lengths actually need and fill the header in place. An overflow table, if
    /// the lengths call for one, goes behind the data.
    ///
    /// A widening moves the data once, by one `copy_within`, and never re-walks the iterator: the
    /// source may be a permutation the caller cannot cheaply replay, and for `PerfectHashIndex` it
    /// is exactly that.
    fn lay_out_blocked<I, S>(
        items: I,
        n: usize,
        data_len: usize,
        fps: Option<&[u8]>,
        limit: usize,
        ranks: Option<&[u32]>,
    ) -> Option<Vec<u8>>
    where
        I: Iterator<Item = S>,
        S: AsRef<str>,
    {
        let wide = if data_len > limit { WIDE_BASE } else { 0 };
        let optimistic_tag = tag_with(BLOCK_U8 | wide, fps.is_some());
        let optimistic = prefix_len(optimistic_tag, n)?;
        let w = if ranks.is_some() { rank_bytes(n) } else { 0 };
        let mut blob = Vec::with_capacity(optimistic + data_len + w * n);
        blob.resize(optimistic, 0);
        let mut lens: Vec<u32> = Vec::with_capacity(n);
        for s in items {
            if lens.len() == n {
                return None; // more strings than the header was sized for
            }
            if let Some(ranks) = ranks {
                blob.extend_from_slice(&ranks[lens.len()].to_le_bytes()[..w]);
            }
            let bytes = s.as_ref().as_bytes();
            blob.extend_from_slice(bytes);
            lens.push(u32::try_from(bytes.len()).ok()?); // no encoding holds a longer key
        }
        let written = blob.len() - optimistic;
        if lens.len() != n {
            return None;
        }
        // The offsets, and the bases with them, count the keys' bytes alone.
        let tag = tag_for(&lens, written - w * n, fps.is_some(), limit);
        let needed = prefix_len(tag, n)?;
        if needed != optimistic {
            move_data(&mut blob, optimistic, written, needed);
        }
        write_head(&mut blob, n, tag);
        let tail = write_offsets(&mut blob, tag, &lens, fps);
        blob.extend_from_slice(&tail);
        Some(blob)
    }

    /// The arena's fixed prefix — header plus offset structure — for strings whose lengths are
    /// known in index order but whose bytes are not yet available. Returns the prefix, the data
    /// length the offsets describe, the tag that encodes them, and the tail to write behind the
    /// data: the overflow table, empty unless the tag carries [`OVERFLOW`].
    ///
    /// This is what lets a builder place the keys without ever holding them: the offsets are
    /// derivable from the lengths alone, so the bytes can be written afterwards, out of order,
    /// straight into a mapped file. Read one back with [`span_at`](Self::span_at).
    ///
    /// Only `build_to_file` writes an arena this way, so this and its reader are behind `mmap` with
    /// it — otherwise an `mph`-without-`mmap` build carries two functions nothing can call.
    #[cfg(feature = "mmap")]
    pub(crate) fn prefix_for_lengths(
        lens: &[u32],
        fps: Option<&[u8]>,
    ) -> (Vec<u8>, usize, u8, Vec<u8>) {
        Self::prefix_for_lengths_limited(lens, fps, NARROW_LIMIT)
    }

    /// [`prefix_for_lengths`](Self::prefix_for_lengths) with the `u64`-base limit injected, as
    /// [`build_exact_limited`](Self::build_exact_limited).
    #[cfg(feature = "mmap")]
    pub(crate) fn prefix_for_lengths_limited(
        lens: &[u32],
        fps: Option<&[u8]>,
        limit: usize,
    ) -> (Vec<u8>, usize, u8, Vec<u8>) {
        let data_len: usize = lens.iter().map(|&l| l as usize).sum();
        let tag = tag_for(lens, data_len, fps.is_some(), limit);
        let mut blob =
            vec![0u8; prefix_len(tag, lens.len()).expect("lengths came from a real corpus")];
        write_head(&mut blob, lens.len(), tag);
        let tail = write_offsets(&mut blob, tag, lens, fps);
        (blob, data_len, tag, tail)
    }

    /// The `(start, end)` of slot `i` within the data region of a prefix built by
    /// [`prefix_for_lengths`](Self::prefix_for_lengths), `tail` being what the same call returned
    /// beside it.
    #[cfg(feature = "mmap")]
    pub(crate) fn span_at(prefix: &[u8], tail: &[u8], tag: u8, i: usize) -> (u64, u64) {
        let n = read_u64(prefix, 0).map_or(0, |n_off| n_off.saturating_sub(1) as usize);
        let overflow = &tail[..tail.len().saturating_sub(TRAILER)];
        let (lo, hi) = entry_of(prefix, || overflow, tag, n, i, None).map_or((0, 0), |e| e.0);
        (lo as u64, hi as u64)
    }

    /// Which of the four encodings this arena uses — for tests that must show they built the
    /// layout they say they are testing.
    #[cfg(any(test, feature = "fuzzing"))]
    pub(crate) fn tag(&self) -> u8 {
        self.tag
    }

    /// Whether every entry carries a fingerprint — see [`FP`].
    #[inline(always)]
    pub(crate) fn has_fingerprints(&self) -> bool {
        self.tag & FP != 0
    }

    /// Number of stored strings.
    pub(crate) fn len(&self) -> usize {
        self.n
    }

    /// The string at index `i`, or `None` if out of range. Borrows the shared source — zero-copy.
    #[cfg(any(test, feature = "fuzzing"))]
    pub(crate) fn get(&self, i: usize) -> Option<&str> {
        self.str_at(self.span(i)?)
    }

    /// [`span`](Self::span) for a caller that knows the arena is ranked as `R` says, so that the
    /// span of an unranked one is read without the rank arithmetic.
    #[inline(always)]
    pub(crate) fn span_in<const R: bool>(&self, i: usize) -> Option<(usize, usize)> {
        Some(self.entry_in::<R>(i, None)?.0)
    }

    /// [`get`](Self::get) for a caller that knows the key's fingerprint: under a layout that
    /// stores them, a slot whose fingerprint is not `fp` answers `None` from the offset line
    /// alone, without the read of the key that is a lookup's second cache miss. Under any other
    /// layout `fp` is ignored.
    #[cfg(test)]
    pub(crate) fn get_matching(&self, i: usize, fp: u8) -> Option<&str> {
        self.str_at(self.span_matching(i, fp)?)
    }

    /// Whether slot `i` holds `key`: equal bytes are the same UTF-8, so the validation a `&str`
    /// costs — one pass over the stored key — is skipped.
    #[inline(always)]
    pub(crate) fn holds(&self, i: usize, key: &[u8]) -> bool {
        self.holds_in::<0>(i, key, None)
    }

    /// [`holds`](Self::holds) for a caller that knows the key's fingerprint, on an arena that
    /// stores them: a slot whose fingerprint is not `fp` answers from the offset line alone,
    /// without the read of the key that is a lookup's second cache miss.
    #[inline(always)]
    pub(crate) fn holds_matching(&self, i: usize, key: &[u8], fp: u8) -> bool {
        self.holds_in::<1>(i, key, Some(fp))
    }

    /// The layouts of narrow bases, with fingerprints as `F` says, read here without a second check
    /// of what the load has proved. A lookup of a long key is only fast under the width of the
    /// reorder buffer, its miss overlapping the next lookup's, and every operation on the path
    /// counts against it. Any other layout takes the general read, which `F` need not match.
    #[inline(always)]
    fn holds_in<const F: usize>(&self, i: usize, key: &[u8], want: Option<u8>) -> bool {
        debug_assert!(!self.ranked, "a ranked arena answers `rank_if_holds`");
        if i >= self.n {
            return false;
        }
        let bytes = self.blob.as_ref();
        let overflow = || &bytes[self.data_end..self.overflow_end];
        let fp = if F == 1 { FP } else { 0 };
        let tag = self.plain;
        let entry = if tag == BLOCK_U16 | fp {
            let at = offsets_start_in(BLOCK_U16, NARROW, F, i);
            // SAFETY: `i < n`, just checked, and the tag names this layout.
            let block = unsafe { self.table_at(bytes, at, block_bytes(B_U16, 2, NARROW, F)) };
            in_block_u16::<F, NARROW>(block, overflow, i, want)
        } else if tag == BLOCK_U8 | fp {
            let at = offsets_start_in(BLOCK_U8, NARROW, F, i);
            // SAFETY: `i < n`, just checked, and the tag names this layout.
            let block = unsafe { self.table_at(bytes, at, block_bytes(B_U8, 1, NARROW, F)) };
            in_block_u8::<F, NARROW>(block, overflow, i, want)
        } else if tag == MERGED | fp {
            // SAFETY: `i < n`, just checked, the tag says merged with `FP` as `F` says, and `bytes`
            // is the arena's blob.
            let Some(((lo, hi), _)) = (unsafe { self.merged_entry::<F>(bytes, i, want) }) else {
                return false;
            };
            debug_assert!(lo <= hi && hi <= self.data_end && self.data_end <= bytes.len());
            // SAFETY: `merged_entry` holds a span to the data, and the data is in the blob.
            return hi - lo == key.len() && unsafe { bytes.get_unchecked(lo..hi) } == key;
        } else {
            let span = self.entry_in::<false>(i, want).map(|e| e.0);
            return span.and_then(|span| self.bytes_at(span)) == Some(key);
        };
        let Some(((lo, hi), _)) = entry else {
            return false;
        };
        if hi > self.data_len || hi - lo != key.len() {
            return false;
        }
        debug_assert!(lo <= hi && hi <= self.data_len);
        debug_assert!(self.data_start + self.data_len <= bytes.len());
        // SAFETY: `lo <= hi <= data_len`, and the load made `data_start + data_len` a position in
        // the blob.
        unsafe { bytes.get_unchecked(self.data_start + lo..self.data_start + hi) == key }
    }

    /// The `len` bytes at `at` of the offset table of a blocked layout.
    ///
    /// # Safety
    ///
    /// `bytes` is the arena's blob, and `at` and `len` name the block of a slot below `n` under the
    /// layout the tag says: among the `n.div_ceil(slots)` blocks `prefix_len` counts, in a prefix
    /// no shorter blob loads with.
    #[inline(always)]
    unsafe fn table_at<'a>(&self, bytes: &'a [u8], at: usize, len: usize) -> &'a [u8] {
        debug_assert!(at + len <= self.data_start && self.data_start <= bytes.len());
        // SAFETY: what the caller promised, above.
        unsafe { bytes.get_unchecked(at..at + len) }
    }

    /// Prefetch the lines slot `i`'s offsets are read from (pipelined batch lookups).
    ///
    /// Two of them under a blocked layout: a block header is 21 or 518 bytes, so its base and the
    /// offset pair 4 + k bytes in are regularly on different cache lines, and pulling in only the
    /// first leaves `ids_of` stalling on the second. Measured on the dictionary, prefetching the
    /// base alone cost `ids_of` 9 % against the flat table it replaced; with both it is level. A
    /// third names the fingerprint byte, which follows the offsets. A merged arena's are named by
    /// [`spans_of`](Self::spans_of).
    #[inline(always)]
    fn prefetch_offsets(&self, i: usize) {
        if i >= self.n {
            return;
        }
        let bytes = self.blob.as_ref();
        let at = offsets_start(self.tag, i);
        crate::blob::prefetch_byte(bytes, at);
        let g = split(self.tag);
        let (slots, width) = match g.layout {
            BLOCK_U8 => (B_U8, 1),
            BLOCK_U16 => (B_U16, 2),
            w => {
                if g.fp == 1 {
                    crate::blob::prefetch_byte(bytes, HEADER + (self.n + 1) * w as usize + i);
                }
                return;
            }
        };
        crate::blob::prefetch_byte(bytes, at + g.base + (i % slots) * width);
        if g.fp == 1 {
            crate::blob::prefetch_byte(bytes, at + g.base + (slots + 1) * width + i % slots);
        }
    }

    /// [`span`](Self::span) of each slot of a batch, each slot's offsets pulled in `ahead` slots
    /// before they are read; `fps`, on an arena that stores fingerprints, decides as
    /// [`span_matching`](Self::span_matching) does. Every slot of an arena has its layout, so the
    /// layout is picked once here instead of per key, and the hints need no range check: a slot's
    /// address is arithmetic, a hint reads nothing, and the slot is checked where it is read.
    pub(crate) fn spans_of(
        &self,
        slots: &[u64],
        fps: &[u8],
        ahead: usize,
    ) -> Vec<Option<(usize, usize)>> {
        let tag = self.plain;
        if self.ranked {
            return self.ranked_spans(slots, fps, ahead);
        }
        if tag == MERGED {
            self.merged_spans::<0>(slots, fps, ahead)
        } else if tag == MERGED | FP {
            self.merged_spans::<1>(slots, fps, ahead)
        } else if tag == BLOCK_U16 {
            self.u16_spans::<0>(slots, fps, ahead)
        } else if tag == BLOCK_U16 | FP {
            self.u16_spans::<1>(slots, fps, ahead)
        } else if tag == BLOCK_U8 {
            self.u8_spans::<0>(slots, fps, ahead)
        } else if tag == BLOCK_U8 | FP {
            self.u8_spans::<1>(slots, fps, ahead)
        } else {
            let prefetch = |s| self.prefetch_offsets(s);
            let entry = |i, want| self.entry_in::<false>(i, want).map(|e| e.0);
            if fps.is_empty() {
                self.spans_with::<0>(slots, fps, ahead, prefetch, entry)
            } else {
                self.spans_with::<1>(slots, fps, ahead, prefetch, entry)
            }
        }
    }

    #[inline(always)]
    fn spans_with<const F: usize>(
        &self,
        slots: &[u64],
        fps: &[u8],
        ahead: usize,
        prefetch: impl Fn(usize),
        entry: impl Fn(usize, Option<u8>) -> Option<(usize, usize)>,
    ) -> Vec<Option<(usize, usize)>> {
        let mut spans = Vec::with_capacity(slots.len());
        for (at, &slot) in slots.iter().enumerate() {
            if let Some(&s) = slots.get(at + ahead) {
                prefetch(s as usize);
            }
            let want = if F == 1 { Some(fps[at]) } else { None };
            let i = slot as usize;
            spans.push(if i < self.n { entry(i, want) } else { None });
        }
        spans
    }

    fn merged_spans<const F: usize>(
        &self,
        slots: &[u64],
        fps: &[u8],
        ahead: usize,
    ) -> Vec<Option<(usize, usize)>> {
        let bytes = self.blob.as_ref();
        let width = u64::from(self.packed.width);
        let table = HEADER + PARAMS + F * self.n;
        self.spans_with::<F>(
            slots,
            fps,
            ahead,
            |s| {
                if F == 1 {
                    crate::blob::prefetch_byte_unchecked(bytes, HEADER + PARAMS + s);
                }
                let at = table + (s as u64 * width / 8) as usize;
                crate::blob::prefetch_byte_unchecked(bytes, at);
                crate::blob::prefetch_byte_unchecked(bytes, at + 7);
            },
            // SAFETY: `i < n`, checked by `spans_with`, the layout is merged, `F` is what the tag
            // says, and `bytes` is the arena's blob.
            |i, want| unsafe { self.merged_entry::<F>(bytes, i, want) }.map(|e| e.0),
        )
    }

    fn u16_spans<const F: usize>(
        &self,
        slots: &[u64],
        fps: &[u8],
        ahead: usize,
    ) -> Vec<Option<(usize, usize)>> {
        let bytes = self.blob.as_ref();
        let overflow = || &bytes[self.data_end..self.overflow_end];
        self.spans_with::<F>(
            slots,
            fps,
            ahead,
            |s| {
                let at = offsets_start_in(BLOCK_U16, NARROW, F, s);
                let k = s % B_U16;
                crate::blob::prefetch_byte_unchecked(bytes, at);
                crate::blob::prefetch_byte_unchecked(bytes, at + NARROW + k * 2);
                if F == 1 {
                    crate::blob::prefetch_byte_unchecked(bytes, at + NARROW + (B_U16 + 1) * 2 + k);
                }
            },
            |i, want| {
                let at = offsets_start_in(BLOCK_U16, NARROW, F, i);
                // SAFETY: `i < n`, checked by `spans_with`, and the tag names this layout.
                let block = unsafe { self.table_at(bytes, at, block_bytes(B_U16, 2, NARROW, F)) };
                self.in_data(in_block_u16::<F, NARROW>(block, overflow, i, want)?.0)
            },
        )
    }

    fn u8_spans<const F: usize>(
        &self,
        slots: &[u64],
        fps: &[u8],
        ahead: usize,
    ) -> Vec<Option<(usize, usize)>> {
        let bytes = self.blob.as_ref();
        let overflow = || &bytes[self.data_end..self.overflow_end];
        self.spans_with::<F>(
            slots,
            fps,
            ahead,
            |s| {
                let at = offsets_start_in(BLOCK_U8, NARROW, F, s);
                let k = s % B_U8;
                crate::blob::prefetch_byte_unchecked(bytes, at);
                crate::blob::prefetch_byte_unchecked(bytes, at + NARROW + k);
                if F == 1 {
                    crate::blob::prefetch_byte_unchecked(bytes, at + NARROW + B_U8 + 1 + k);
                }
            },
            |i, want| {
                let at = offsets_start_in(BLOCK_U8, NARROW, F, i);
                // SAFETY: `i < n`, checked by `spans_with`, and the tag names this layout.
                let block = unsafe { self.table_at(bytes, at, block_bytes(B_U8, 1, NARROW, F)) };
                self.in_data(in_block_u8::<F, NARROW>(block, overflow, i, want)?.0)
            },
        )
    }

    /// A span relative to the data region, as the blob's position it stands for; `None` past the
    /// data, as a corrupt blob's may be.
    #[inline(always)]
    fn in_data(&self, (lo, hi): (usize, usize)) -> Option<(usize, usize)> {
        (hi <= self.data_len).then_some((self.data_start + lo, self.data_start + hi))
    }

    /// Absolute `(start, end)` byte span of slot `i` in the blob, or `None` if out of range /
    /// corrupt. Splitting `get` into span + [`str_at`](Self::str_at) lets a batch caller prefetch
    /// the data bytes between the two.
    #[inline(always)]
    pub(crate) fn span(&self, i: usize) -> Option<(usize, usize)> {
        Some(self.entry(i, None)?.0)
    }

    /// [`span`](Self::span) with the fingerprint filter of [`get_matching`](Self::get_matching).
    #[cfg(any(test, feature = "fuzzing"))]
    pub(crate) fn span_matching(&self, i: usize, fp: u8) -> Option<(usize, usize)> {
        Some(self.entry(i, Some(fp))?.0)
    }

    /// Slot `i`'s span and fingerprint; `None` for a slot whose stored fingerprint is not `want`,
    /// decided before its offsets are read — see [`entry_of`].
    #[inline(always)]
    fn entry(&self, i: usize, want: Option<u8>) -> Option<((usize, usize), u8)> {
        if self.ranked {
            self.entry_in::<true>(i, want)
        } else {
            self.entry_in::<false>(i, want)
        }
    }

    /// [`entry`](Self::entry) of an arena that is ranked as `R` says.
    #[inline(always)]
    fn entry_in<const R: bool>(&self, i: usize, want: Option<u8>) -> Option<((usize, usize), u8)> {
        debug_assert_eq!(R, self.ranked);
        if i >= self.n {
            return None;
        }
        let bytes = self.blob.as_ref();
        if split(self.tag).layout == MERGED {
            // SAFETY: `i < n`, just checked, the layout is merged, `F` follows the tag's `FP` bit,
            // and `bytes` is the arena's blob.
            return unsafe {
                match (self.tag & FP != 0, R) {
                    (true, false) => self.merged_entry::<1>(bytes, i, want),
                    (false, false) => self.merged_entry::<0>(bytes, i, want),
                    (true, true) => self.merged_ranked::<1>(bytes, i, want).map(|e| (e.0, e.1)),
                    (false, true) => self.merged_ranked::<0>(bytes, i, want).map(|e| (e.0, e.1)),
                }
            };
        }
        self.blocked_entry::<R>(bytes, i, want)
    }

    /// [`entry_in`](Self::entry_in) under every layout but the merged one.
    #[inline(always)]
    fn blocked_entry<const R: bool>(
        &self,
        bytes: &[u8],
        i: usize,
        want: Option<u8>,
    ) -> Option<((usize, usize), u8)> {
        let overflow = || &bytes[self.data_end..self.overflow_end];
        let ((lo, hi), fp) = entry_of(bytes, overflow, self.tag, self.n, i, want)?;
        if hi > self.keys_len {
            return None;
        }
        // Behind the rank bytes of slots `0..=i`.
        let at = if R {
            self.rank_base + self.rank_w * i
        } else {
            self.data_start
        };
        Some(((at + lo, at + hi), fp))
    }

    /// [`entry`](Self::entry) under the merged layout: the fingerprint, from its row when `F` says
    /// there is one, decides before the entry is read.
    ///
    /// # Safety
    ///
    /// `i < n`, the layout is merged, `F` is 1 exactly when the tag has `FP`, and `bytes` is the
    /// arena's blob: together these put the fingerprint in its row and the eight bytes the entry is
    /// read from inside the table.
    #[inline(always)]
    unsafe fn merged_entry<const F: usize>(
        &self,
        bytes: &[u8],
        i: usize,
        want: Option<u8>,
    ) -> Option<((usize, usize), u8)> {
        let fp = if F == 1 {
            // SAFETY: `i < n`, and the load counted `n` bytes of fingerprints under `F` in the
            // prefix.
            unsafe { *bytes.get_unchecked(HEADER + PARAMS + i) }
        } else {
            0
        };
        if F == 1 && want.is_some_and(|w| w != fp) {
            return None;
        }
        let p = self.packed;
        // `i < n`, and the load held `n * width` to what fits this platform. `width` is at most
        // `MAX_WIDTH`, so nothing below reaches 2^64 either, and the one bound takes them all.
        let bit = i as u64 * u64::from(p.width);
        let table = HEADER + PARAMS + F * self.n;
        let at = table + (bit / 8) as usize;
        debug_assert!(i < self.n && at + 8 <= self.data_start && self.data_start <= bytes.len());
        // SAFETY: the load refused a blob shorter than `table + ⌈n·width / 8⌉ + PAD` and an entry of
        // no bits, so with `i < n` the entry's first byte is at least one below the table's end,
        // and `PAD` holds the other seven. The compare this leaves out is on every
        // lookup, and a lookup of a long key is only fast under the reorder buffer's width.
        let raw = u64::from_le_bytes(
            unsafe { bytes.get_unchecked(at..at + 8) }
                .try_into()
                .unwrap(),
        );
        let word = (raw >> (bit % 8)) & p.mask;
        let (start, field) = (word >> p.len_bits, word & p.field_mask);
        let len = if field == p.escape {
            escaped_len(&bytes[self.data_end..self.overflow_end], i)? as u64
        } else {
            u64::from(p.min_len) + field
        };
        if start + len > self.data_len as u64 {
            return None;
        }
        let lo = self.data_start + start as usize;
        Some(((lo, lo + len as usize), fp))
    }

    /// [`merged_entry`](Self::merged_entry) of a ranked arena, and the rank its entry holds, not
    /// yet held to `n`: the start is the field between the length and the rank.
    ///
    /// # Safety
    ///
    /// As for `merged_entry`.
    #[inline(always)]
    unsafe fn merged_ranked<const F: usize>(
        &self,
        bytes: &[u8],
        i: usize,
        want: Option<u8>,
    ) -> Option<((usize, usize), u8, u64)> {
        let fp = if F == 1 {
            // SAFETY: as in `merged_entry`.
            unsafe { *bytes.get_unchecked(HEADER + PARAMS + i) }
        } else {
            0
        };
        if F == 1 && want.is_some_and(|w| w != fp) {
            return None;
        }
        let p = self.packed;
        let bit = i as u64 * u64::from(p.width);
        let table = HEADER + PARAMS + F * self.n;
        let at = table + (bit / 8) as usize;
        debug_assert!(i < self.n && at + 8 <= self.data_start && self.data_start <= bytes.len());
        // SAFETY: as in `merged_entry`; the rank field is inside the entry's width.
        let raw = u64::from_le_bytes(
            unsafe { bytes.get_unchecked(at..at + 8) }
                .try_into()
                .unwrap(),
        );
        let word = (raw >> (bit % 8)) & p.mask;
        let (start, field) = ((word >> p.len_bits) & p.start_mask, word & p.field_mask);
        let len = if field == p.escape {
            escaped_len(&bytes[self.data_end..self.overflow_end], i)? as u64
        } else {
            u64::from(p.min_len) + field
        };
        if start + len > self.data_len as u64 {
            return None;
        }
        let lo = self.data_start + start as usize;
        Some(((lo, lo + len as usize), fp, word >> p.rank_shift))
    }

    /// The rank slot `i` of a ranked arena stores, if its key is `key`: what
    /// [`holds`](Self::holds) answers `true` to. A rank of `n` or more, which only a crafted blob
    /// holds, answers `None`, as a different key does.
    #[inline(always)]
    pub(crate) fn rank_if_holds(&self, i: usize, key: &[u8]) -> Option<u32> {
        self.rank_in::<0>(i, key, None)
    }

    /// [`rank_if_holds`](Self::rank_if_holds) with the fingerprint filter of
    /// [`holds_matching`](Self::holds_matching).
    #[inline(always)]
    pub(crate) fn rank_if_holds_matching(&self, i: usize, key: &[u8], fp: u8) -> Option<u32> {
        self.rank_in::<1>(i, key, Some(fp))
    }

    /// [`holds_in`](Self::holds_in) of a ranked arena. A merged entry hands over its rank with the
    /// span, and the rank is held to `n` before the key is compared: the compare is a call, and a
    /// value still needed after it has to be saved across it. A blocked arena's rank is in the
    /// bytes in front of the key and read after the compare, for no more instructions: the
    /// compare's wide first load has brought the line in. Read first, the rank's load misses alone
    /// and the compare's reach into the next line is a second miss — 0.43 more simulated D1
    /// misses a hit on a million domains, against 0.06 this way round.
    #[inline(always)]
    fn rank_in<const F: usize>(&self, i: usize, key: &[u8], want: Option<u8>) -> Option<u32> {
        debug_assert!(self.ranked);
        if i >= self.n {
            return None;
        }
        let bytes = self.blob.as_ref();
        let overflow = || &bytes[self.data_end..self.overflow_end];
        let fp = if F == 1 { FP } else { 0 };
        let tag = self.plain;
        let entry = if tag == BLOCK_U16 | fp {
            let at = offsets_start_in(BLOCK_U16, NARROW, F, i);
            // SAFETY: `i < n`, just checked, and the tag names this layout.
            let block = unsafe { self.table_at(bytes, at, block_bytes(B_U16, 2, NARROW, F)) };
            in_block_u16::<F, NARROW>(block, overflow, i, want)
        } else if tag == BLOCK_U8 | fp {
            let at = offsets_start_in(BLOCK_U8, NARROW, F, i);
            // SAFETY: `i < n`, just checked, and the tag names this layout.
            let block = unsafe { self.table_at(bytes, at, block_bytes(B_U8, 1, NARROW, F)) };
            in_block_u8::<F, NARROW>(block, overflow, i, want)
        } else if tag == MERGED | fp {
            // SAFETY: `i < n`, just checked, the tag says merged with `FP` as `F` says, and `bytes`
            // is the arena's blob.
            let ((lo, hi), _, rank) = unsafe { self.merged_ranked::<F>(bytes, i, want) }?;
            if rank >= self.n as u64 || hi - lo != key.len() {
                return None;
            }
            debug_assert!(lo <= hi && hi <= self.data_end && self.data_end <= bytes.len());
            // SAFETY: `merged_ranked` holds a span to the data, and the data is in the blob.
            return (unsafe { bytes.get_unchecked(lo..hi) } == key).then_some(rank as u32);
        } else {
            let span = self.entry_in::<true>(i, want)?.0;
            return (self.bytes_at(span)? == key).then(|| self.rank_at(i))?;
        };
        let ((lo, hi), _) = entry?;
        // Within the keys' bytes, so within the data with the `rank_w · (i + 1)` bytes of ranks
        // in front of it: `i < n`, and the load made `keys_len + rank_w · n` the data's length.
        if hi > self.keys_len || hi - lo != key.len() {
            return None;
        }
        let at = self.rank_base + self.rank_w * i + lo;
        debug_assert!(at >= 4 && at + key.len() <= self.data_start + self.data_len);
        // SAFETY: `at + key.len()` is within the data, as above, and the load made `data_start +
        // data_len` a position in the blob.
        if unsafe { bytes.get_unchecked(at..at + key.len()) } != key {
            return None;
        }
        // SAFETY: `at` is at least `data_start + rank_w`, past the arena's 9-byte header, and at
        // most where the data ends.
        let word = u32::from_le_bytes(
            unsafe { bytes.get_unchecked(at - 4..at) }
                .try_into()
                .unwrap(),
        );
        let rank = word >> self.rank_shift;
        ((rank as usize) < self.n).then_some(rank)
    }

    /// The rank of slot `i` of a ranked arena, `None` past the slots or at a rank of `n` or more.
    pub(crate) fn rank_at(&self, i: usize) -> Option<u32> {
        debug_assert!(self.ranked);
        if i >= self.n {
            return None;
        }
        if split(self.tag).layout == MERGED {
            let bytes = self.blob.as_ref();
            // SAFETY: `i < n`, just checked, the layout is merged, `F` follows the tag's `FP` bit,
            // and `bytes` is the arena's blob.
            let rank = unsafe {
                if self.tag & FP != 0 {
                    self.merged_ranked::<1>(bytes, i, None)
                } else {
                    self.merged_ranked::<0>(bytes, i, None)
                }
            }?
            .2;
            return u32::try_from(rank).ok().filter(|&r| (r as usize) < self.n);
        }
        self.rank_before(self.entry_in::<true>(i, None)?.0.0)
    }

    /// The rank stored in the `rank_w` bytes before position `at`, the start of a key.
    fn rank_before(&self, at: usize) -> Option<u32> {
        let mut le = [0u8; 4];
        le[..self.rank_w].copy_from_slice(self.blob.as_ref().get(at - self.rank_w..at)?);
        Some(u32::from_le_bytes(le)).filter(|&r| (r as usize) < self.n)
    }

    /// [`spans_of`](Self::spans_of) over a ranked arena, every span read the general way.
    fn ranked_spans(&self, slots: &[u64], fps: &[u8], ahead: usize) -> Vec<Option<(usize, usize)>> {
        let bytes = self.blob.as_ref();
        let merged = split(self.tag).layout == MERGED;
        let width = u64::from(self.packed.width);
        let table = HEADER + PARAMS + split(self.tag).fp * self.n;
        let prefetch = |s: usize| {
            if merged {
                let at = table + (s as u64 * width / 8) as usize;
                crate::blob::prefetch_byte_unchecked(bytes, at);
                crate::blob::prefetch_byte_unchecked(bytes, at + 7);
            } else {
                self.prefetch_offsets(s);
            }
        };
        let entry = |i, want| self.entry_in::<true>(i, want).map(|e| e.0);
        if fps.is_empty() {
            self.spans_with::<0>(slots, fps, ahead, prefetch, entry)
        } else {
            self.spans_with::<1>(slots, fps, ahead, prefetch, entry)
        }
    }

    #[inline(always)]
    pub(crate) fn prefetch_span(&self, span: (usize, usize)) {
        crate::blob::prefetch_byte(self.blob.as_ref(), span.0);
    }

    #[inline(always)]
    pub(crate) fn str_at(&self, span: (usize, usize)) -> Option<&str> {
        let bytes = self.bytes_at(span)?;
        if all_ascii(bytes) {
            // SAFETY: every byte is below 0x80, and such a sequence is UTF-8.
            return Some(unsafe { std::str::from_utf8_unchecked(bytes) });
        }
        std::str::from_utf8(bytes).ok()
    }

    /// The bytes of `span`, unvalidated — see [`bytes`](Self::bytes).
    #[inline(always)]
    pub(crate) fn bytes_at(&self, span: (usize, usize)) -> Option<&[u8]> {
        self.blob.as_ref().get(span.0..span.1)
    }

    /// The bytes of the key at slot `i`, unvalidated; `None` past the slots or at a corrupt entry.
    pub(crate) fn bytes_of(&self, i: usize) -> Option<&[u8]> {
        self.bytes_at(self.span(i)?)
    }

    /// The serialised layout, borrowed: the arena already *is* its own blob, so writing it out
    /// never needs a copy.
    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.blob.as_ref()
    }

    /// Serialise to the layout it already holds (a test convenience; production paths borrow
    /// [`as_bytes`](Self::as_bytes)).
    #[cfg(test)]
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        self.blob.as_ref().to_vec()
    }

    /// Parse an owned blob (copies once) — a test convenience; production loads go through
    /// [`StringArena::from_shared`] (owned or memory-mapped).
    #[cfg(test)]
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, IndexError> {
        Self::from_shared(SharedBytes::copy_of(bytes), false)
    }

    /// View a shared blob without copying, validating the header (untrusted input): the tag must be
    /// one this format defines, the offset structure must fit, an overflow table must fit behind
    /// the data, and the offsets' ends must span the data.
    /// Individual offsets are bounds-checked lazily in [`get`](StringArena::get), so a
    /// memory-mapped load stays instant (no `O(n)` scan). A merged arena's keys overlap, so its
    /// two ends say nothing about the rest and are not checked either: an entry is held inside the
    /// data where it is read, and a `&str` is only ever handed out validated.
    ///
    /// An arena the index around it says is `ranked` holds its ranks in the data, so the offsets
    /// span all of it but `rank_bytes · n` bytes, and a merged entry is wider by [`rank_bits`].
    /// Ranks are not read here, so not checked: [`rank_at`](Self::rank_at) and
    /// [`rank_if_holds`](Self::rank_if_holds) hold each to `n` where they read it.
    pub(crate) fn from_shared(blob: SharedBytes, ranked: bool) -> Result<Self, IndexError> {
        let bytes = blob.as_ref();
        // Header-supplied, so converted checked: a count that does not fit this platform's `usize`
        // must fail here rather than truncate on a 32-bit target.
        let n_off = usize::try_from(read_u64(bytes, 0)?)
            .map_err(|_| IndexError::Format("arena: offset count out of range"))?;
        if n_off == 0 {
            return Err(IndexError::Format("arena: zero offsets (need at least 1)"));
        }
        let n = n_off - 1;
        // `4 | 8`: `NARROW` and `WIDE` as tag bytes; a flat table never carries `WIDE_BASE`.
        let tag = match bytes.get(8) {
            Some(&t) if matches!(split(t).layout, BLOCK_U8 | BLOCK_U16) => t,
            Some(&t) if matches!(t & !FP, 4 | 8) => t,
            Some(&t) if t & !(FP | OVERFLOW) == MERGED => t,
            _ => return Err(IndexError::Format("arena: unknown offset encoding")),
        };
        let merged = split(tag).layout == MERGED;
        let (data_start, merged_len, packed) = if merged {
            let (start, len, packed) = Packed::read(bytes, tag, n, ranked)?;
            (start, Some(len), packed)
        } else {
            let start =
                prefix_len(tag, n).ok_or(IndexError::Format("arena: offset table too large"))?;
            (start, None, Packed::default())
        };
        if bytes.len() < data_start {
            return Err(IndexError::Format("arena: truncated offset table"));
        }
        let (data_end, overflow_end) = if tag & OVERFLOW != 0 {
            let trailer = bytes
                .len()
                .checked_sub(TRAILER)
                .filter(|&t| t >= data_start)
                .ok_or(IndexError::Format("arena: truncated overflow table"))?;
            let len = usize::try_from(read_u64(bytes, trailer)?)
                .ok()
                .filter(|&len| len <= trailer - data_start && len % overflow_entry_bytes(tag) == 0)
                .ok_or(IndexError::Format("arena: overflow table does not fit"))?;
            (trailer - len, trailer)
        } else {
            (bytes.len(), bytes.len())
        };
        let data_len = data_end - data_start;
        if let Some(len) = merged_len {
            if len != data_len as u64 {
                return Err(IndexError::Format(
                    "arena: merged data is not the length its header names",
                ));
            }
            return Ok(Self {
                blob,
                n,
                data_start,
                data_end,
                data_len,
                overflow_end,
                plain: tag & !OVERFLOW,
                tag,
                packed,
                ranked,
                rank_w: 0,
                rank_shift: 0,
                rank_base: data_start,
                keys_len: data_len,
            });
        }
        let rank_w = if ranked { rank_bytes(n) } else { 0 };
        let overflow = || &bytes[data_end..overflow_end];
        // The two ends: the first key starts the data (so a blocked layout's first base is 0) and
        // the last one finishes it. Everything between is checked at the access that reads it.
        let ends = match n {
            0 => (0, 0),
            _ => {
                let first = entry_of(bytes, overflow, tag, n, 0, None)
                    .ok_or(IndexError::Format("arena: unreadable first offset"))?;
                let last = entry_of(bytes, overflow, tag, n, n - 1, None)
                    .ok_or(IndexError::Format("arena: unreadable last offset"))?;
                (first.0.0, last.0.1)
            }
        };
        let keys_len = rank_w
            .checked_mul(n)
            .and_then(|ranks| data_len.checked_sub(ranks));
        if Some(ends) != keys_len.map(|len| (0, len)) {
            return Err(IndexError::Format("arena: offsets do not span the data"));
        }
        Ok(Self {
            blob,
            n,
            data_start,
            data_end,
            data_len,
            overflow_end,
            plain: tag & !OVERFLOW,
            tag,
            packed,
            ranked,
            rank_w,
            rank_shift: 32 - 8 * rank_w as u32,
            rank_base: data_start + rank_w,
            keys_len: data_len - rank_w * n,
        })
    }
}

impl Packed {
    /// The entry geometry a merged arena's header names, where its data starts, and how long it
    /// says the data is.
    fn read(
        bytes: &[u8],
        tag: u8,
        n: usize,
        ranked: bool,
    ) -> Result<(usize, u64, Self), IndexError> {
        let p = bytes
            .get(HEADER..HEADER + PARAMS)
            .ok_or(IndexError::Format("arena: truncated merged header"))?;
        let min_len = u32::from_le_bytes(p[..4].try_into().unwrap());
        let (len_bits, start_bits) = (u32::from(p[4]), u32::from(p[5]));
        let data_len = u64::from_le_bytes(p[6..14].try_into().unwrap());
        let rank_field = if ranked { rank_bits(n) } else { 0 };
        let width = start_bits + len_bits + rank_field;
        if width > MAX_WIDTH {
            return Err(IndexError::Format("arena: merged entries too wide"));
        }
        // The table's size bounds `n` only through `n · width`: at zero width any count fits, and
        // the arena would claim it. And the eight-byte read of an entry stays in the table only
        // if the entry has a bit: no build writes one without.
        if width == 0 && n > 0 {
            return Err(IndexError::Format("arena: zero-width merged entries"));
        }
        let entries = (n as u64)
            .checked_mul(u64::from(width))
            .map(|bits| bits.div_ceil(8))
            .and_then(|b| usize::try_from(b).ok())
            .and_then(|b| b.checked_add(HEADER + PARAMS + PAD))
            .and_then(|b| b.checked_add(if tag & FP != 0 { n } else { 0 }))
            .ok_or(IndexError::Format("arena: offset table too large"))?;
        Ok((
            entries,
            data_len,
            Self {
                width,
                len_bits,
                min_len,
                mask: (1u64 << width) - 1,
                field_mask: (1u64 << len_bits) - 1,
                escape: if len_bits > 0 {
                    (1u64 << len_bits) - 1
                } else {
                    u64::MAX
                },
                start_mask: (1u64 << start_bits) - 1,
                rank_shift: start_bits + len_bits,
            },
        ))
    }
}

/// What a tag says, split into the three things the arithmetic needs: which of the four encodings,
/// how wide a block's base is, and whether a fingerprint byte follows each slot — the last as `0`
/// or `1`, so the stride arithmetic can add it.
#[derive(Clone, Copy)]
struct Geometry {
    layout: u8,
    base: usize,
    fp: usize,
}

#[inline(always)]
fn split(tag: u8) -> Geometry {
    Geometry {
        layout: tag & !(FP | WIDE_BASE | OVERFLOW),
        base: if tag & WIDE_BASE != 0 { WIDE } else { NARROW },
        fp: usize::from(tag & FP != 0),
    }
}

fn tag_with(kind: u8, fingerprints: bool) -> u8 {
    if fingerprints { kind | FP } else { kind }
}

/// One block header: a base of `base` bytes, `slots + 1` offsets of `width` bytes and, with
/// fingerprints, one byte more per slot — behind the offsets, so the fencepost offset stays where
/// it is.
#[inline(always)]
const fn block_bytes(slots: usize, width: usize, base: usize, fp: usize) -> usize {
    base + (slots + 1) * width + slots * fp
}

/// Bytes from the start of the arena to the start of its data, or `None` if a header-supplied `n`
/// makes that overflow.
fn prefix_len(tag: u8, n: usize) -> Option<usize> {
    let g = split(tag);
    let table = match g.layout {
        BLOCK_U8 => n
            .div_ceil(B_U8)
            .checked_mul(block_bytes(B_U8, 1, g.base, g.fp))?,
        BLOCK_U16 => n
            .div_ceil(B_U16)
            .checked_mul(block_bytes(B_U16, 2, g.base, g.fp))?,
        w => n.checked_mul(w as usize + g.fp)?.checked_add(w as usize)?,
    };
    table.checked_add(HEADER)
}

/// One overflow entry: `slots + 1` cumulative offsets, each as wide as the block's base, or a
/// merged arena's `[slot u32][len u32]`.
fn overflow_entry_bytes(tag: u8) -> usize {
    let g = split(tag);
    if g.layout == MERGED {
        return SLOT_LEN;
    }
    let slots = if g.layout == BLOCK_U16 { B_U16 } else { B_U8 };
    (slots + 1) * g.base
}

/// Where slot `i`'s offsets live: its block header, or its pair of flat entries.
#[inline(always)]
fn offsets_start(tag: u8, i: usize) -> usize {
    let g = split(tag);
    offsets_start_in(g.layout, g.base, g.fp, i)
}

#[inline(always)]
fn offsets_start_in(layout: u8, base: usize, fp: usize, i: usize) -> usize {
    match layout {
        BLOCK_U8 => HEADER + (i / B_U8) * block_bytes(B_U8, 1, base, fp),
        BLOCK_U16 => HEADER + (i / B_U16) * block_bytes(B_U16, 2, base, fp),
        w => HEADER + i * w as usize,
    }
}

/// Slot `i`'s `(start, end)` relative to the data region and, under a tag with [`FP`], its
/// fingerprint (`0` otherwise). `None` if the structure is too short for it or the pair runs
/// backwards — a corrupt blob answers "no such key", never a wild slice. `n` locates a flat
/// table's fingerprint row, which follows its `n + 1` offsets; `overflow` yields the arena's
/// overflow table, empty when its tag has none, for a block that marks its offsets as living
/// there — a closure, so the slice is made only on the path that reads it and the block the
/// other 999 999 keys take carries nothing for it. `want`, under a tag with [`FP`], is a
/// fingerprint the slot's must equal, checked before its offsets are read: a probe it rules out
/// costs the fingerprint byte alone. That is not only the work saved — an absent probe runs
/// about 255 instructions, the width of the reorder buffer, and it is only that short because
/// its one cache miss overlaps the next probe's; when a marker check and a longer function
/// pushed the path past that, absent probes under fingerprints slowed from 89 to 99 ns, and
/// deciding on the fingerprint first took them to 75.
///
/// The fingerprint and base-width bits are decided once, into a copy specialised on them, so the
/// layout without either keeps the constant strides it had before the bits existed.
#[inline(always)]
fn entry_of<'a>(
    bytes: &'a [u8],
    overflow: impl FnOnce() -> &'a [u8],
    tag: u8,
    n: usize,
    i: usize,
    want: Option<u8>,
) -> Option<((usize, usize), u8)> {
    let g = split(tag);
    match (g.fp, g.base) {
        (0, NARROW) => entry_in::<0, NARROW>(bytes, overflow, g.layout, n, i, want),
        (0, _) => entry_in::<0, WIDE>(bytes, overflow, g.layout, n, i, want),
        (_, NARROW) => entry_in::<1, NARROW>(bytes, overflow, g.layout, n, i, want),
        _ => entry_in::<1, WIDE>(bytes, overflow, g.layout, n, i, want),
    }
}

#[inline(always)]
fn entry_in<'a, const F: usize, const B: usize>(
    bytes: &'a [u8],
    overflow: impl FnOnce() -> &'a [u8],
    layout: u8,
    n: usize,
    i: usize,
    want: Option<u8>,
) -> Option<((usize, usize), u8)> {
    let at = offsets_start_in(layout, B, F, i);
    match layout {
        BLOCK_U8 => {
            let block = bytes.get(at..at.checked_add(block_bytes(B_U8, 1, B, F))?)?;
            in_block_u8::<F, B>(block, overflow, i, want)
        }
        BLOCK_U16 => {
            let block = bytes.get(at..at.checked_add(block_bytes(B_U16, 2, B, F))?)?;
            in_block_u16::<F, B>(block, overflow, i, want)
        }
        w => {
            let width = w as usize;
            let fp = if F == 1 {
                *bytes.get(HEADER + (n + 1) * width + i)?
            } else {
                0
            };
            if F == 1 && want.is_some_and(|w| w != fp) {
                return None;
            }
            let lo = usize::try_from(read_offset(bytes, at, width).ok()?).ok()?;
            let hi = usize::try_from(read_offset(bytes, at + width, width).ok()?).ok()?;
            Some((span_from(0, lo, hi)?, fp))
        }
    }
}

/// [`entry_in`] over slot `i`'s block of one-byte offsets.
#[inline(always)]
fn in_block_u8<'a, const F: usize, const B: usize>(
    block: &[u8],
    overflow: impl FnOnce() -> &'a [u8],
    i: usize,
    want: Option<u8>,
) -> Option<((usize, usize), u8)> {
    let k = i % B_U8;
    let fp = if F == 1 { block[B + B_U8 + 1 + k] } else { 0 };
    if F == 1 && want.is_some_and(|w| w != fp) {
        return None;
    }
    let base = read_word::<B>(block)?;
    let span = if block[B] == 0 {
        span_from(base, block[B + k] as usize, block[B + k + 1] as usize)?
    } else {
        overflow_span::<B>(overflow(), &block[B + 1..], B_U8, k, base)?
    };
    Some((span, fp))
}

/// [`entry_in`] over slot `i`'s block of two-byte offsets.
#[inline(always)]
fn in_block_u16<'a, const F: usize, const B: usize>(
    block: &[u8],
    overflow: impl FnOnce() -> &'a [u8],
    i: usize,
    want: Option<u8>,
) -> Option<((usize, usize), u8)> {
    let k = i % B_U16;
    let fp = if F == 1 {
        block[B + (B_U16 + 1) * 2 + k]
    } else {
        0
    };
    if F == 1 && want.is_some_and(|w| w != fp) {
        return None;
    }
    let base = read_word::<B>(block)?;
    let span = if (block[B] | block[B + 1]) == 0 {
        let p = B + k * 2;
        let lo = u16::from_le_bytes(block[p..p + 2].try_into().unwrap()) as usize;
        let hi = u16::from_le_bytes(block[p + 2..p + 4].try_into().unwrap()) as usize;
        span_from(base, lo, hi)?
    } else {
        overflow_span::<B>(overflow(), &block[B + 2..], B_U16, k, base)?
    };
    Some((span, fp))
}

/// The span of slot `k` in a block whose offsets live in the overflow table: `row` is the block's
/// offset row past its all-ones first offset, so the entry's index is its first base-wide word.
/// Out of line and cold: this is the one block in a million, so the hot path keeps its size and
/// its fall-through — without the attribute the compiler laid the call out as the straight path
/// and made every other block jump around it, which cost an absent probe under fingerprints
/// 12 ns of its 90.
#[cold]
#[inline(never)]
fn overflow_span<const B: usize>(
    overflow: &[u8],
    row: &[u8],
    slots: usize,
    k: usize,
    base: usize,
) -> Option<(usize, usize)> {
    let entry_bytes = (slots + 1) * B;
    let start = read_word::<B>(row)?.checked_mul(entry_bytes)?;
    let entry = overflow.get(start..start.checked_add(entry_bytes)?)?;
    let lo = read_word::<B>(&entry[k * B..])?;
    let hi = read_word::<B>(&entry[(k + 1) * B..])?;
    span_from(base, lo, hi)
}

/// The length of merged slot `i`, whose field escaped, from the overflow table: a build writes its
/// entries in slot order, and the load does not check that, so a crafted table's search finds a
/// wrong length or none, each held to the data like any other. Cold, as [`overflow_span`] is, for
/// the same reason.
#[cold]
#[inline(never)]
fn escaped_len(table: &[u8], i: usize) -> Option<usize> {
    let slot = u32::try_from(i).ok()?;
    let at =
        |j: usize| u32::from_le_bytes(table[j * SLOT_LEN..j * SLOT_LEN + 4].try_into().unwrap());
    let (mut lo, mut hi) = (0, table.len() / SLOT_LEN);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if at(mid) < slot {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    (lo < table.len() / SLOT_LEN && at(lo) == slot).then(|| {
        u32::from_le_bytes(
            table[lo * SLOT_LEN + 4..(lo + 1) * SLOT_LEN]
                .try_into()
                .unwrap(),
        ) as usize
    })
}

/// A base-wide word — a block's base, an overflow entry's index or offset — `u32` or `u64` by `B`;
/// `None` where a `u64` one does not fit this platform's `usize`: a blob past 4 GiB answers "no
/// such key" on a 32-bit target, never a truncated address.
#[inline(always)]
fn read_word<const B: usize>(bytes: &[u8]) -> Option<usize> {
    if B == WIDE {
        usize::try_from(u64::from_le_bytes(bytes[..8].try_into().unwrap())).ok()
    } else {
        Some(u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize)
    }
}

#[inline(always)]
fn span_from(base: usize, lo: usize, hi: usize) -> Option<(usize, usize)> {
    if hi < lo {
        return None;
    }
    Some((base.checked_add(lo)?, base.checked_add(hi)?))
}

/// The encoding for these lengths. Blocks of 16 with one-byte offsets whenever no run of 16 keys
/// spans more than 255 bytes, as always. Otherwise the cheapest by bytes of: those blocks with an
/// overflow entry for every run that does not fit, blocks of 256 with two-byte offsets (and entries
/// of their own for a run past 64 KiB), or the flat table — ties to the narrower. So one long key
/// among short ones costs an entry, while a corpus of long keys takes the wider blocks it always
/// took. Bases, and with them entries and indices, are `u64` once the data passes `limit` (4 GiB
/// outside the tests).
fn tag_for(lens: &[u32], data_len: usize, fingerprints: bool, limit: usize) -> u8 {
    let wide = if data_len > limit { WIDE_BASE } else { 0 };
    let base = if wide != 0 { WIDE } else { NARROW };
    let fp = usize::from(fingerprints);
    let n = lens.len() as u64;
    let blocked = |slots: usize, width: usize, most: u64| {
        let overflowing = lens
            .chunks(slots)
            .filter(|c| c.iter().map(|&l| u64::from(l)).sum::<u64>() > most)
            .count() as u64;
        let bytes = n.div_ceil(slots as u64) * block_bytes(slots, width, base, fp) as u64
            + overflowing * ((slots + 1) * base) as u64
            + if overflowing > 0 { TRAILER as u64 } else { 0 };
        (bytes, if overflowing > 0 { OVERFLOW } else { 0 })
    };
    let (u8_bytes, u8_overflow) = blocked(B_U8, 1, u64::from(u8::MAX));
    let kind = if u8_overflow == 0 {
        BLOCK_U8 | wide
    } else {
        let (u16_bytes, u16_overflow) = blocked(B_U16, 2, u64::from(u16::MAX));
        let flat_bytes = (n + 1) * base as u64 + n * fp as u64;
        let mut best = (u8_bytes, BLOCK_U8 | wide | OVERFLOW);
        for candidate in [
            (u16_bytes, BLOCK_U16 | wide | u16_overflow),
            (flat_bytes, base as u8),
        ] {
            if candidate.0 < best.0 {
                best = candidate;
            }
        }
        best.1
    };
    tag_with(kind, fingerprints)
}

/// The bytes [`lay_out_blocked`](StringArena::lay_out_blocked) writes for these lengths: the
/// prefix of the layout [`tag_for`] picks, the data, and the overflow table with its trailer.
/// `None` only where the prefix would not fit a `usize`, which no arena the build can hold reaches.
fn blocked_len(lens: &[u32], data_len: usize, fingerprints: bool, limit: usize) -> Option<usize> {
    let tag = tag_for(lens, data_len, fingerprints, limit);
    let tail = if tag & OVERFLOW != 0 {
        let (slots, most) = match split(tag).layout {
            BLOCK_U16 => (B_U16, u64::from(u16::MAX)),
            _ => (B_U8, u64::from(u8::MAX)),
        };
        let overflowing = lens
            .chunks(slots)
            .filter(|c| c.iter().map(|&l| u64::from(l)).sum::<u64>() > most)
            .count();
        overflowing * overflow_entry_bytes(tag) + TRAILER
    } else {
        0
    };
    prefix_len(tag, lens.len())?
        .checked_add(data_len)?
        .checked_add(tail)
}

/// The geometry of a merged arena over `spans` — `(start, length)` per slot — and the bytes it
/// takes. The length field is as wide as makes the whole smallest: every bit it saves on `n`
/// entries is weighed against the eight bytes of each length it then sends to the overflow table.
/// `None` when no width fits an entry in [`MAX_WIDTH`] bits.
struct MergedShape {
    min_len: u32,
    len_bits: u32,
    start_bits: u32,
    width: u32,
    escaped: usize,
    bytes: usize,
}

impl MergedShape {
    fn of(
        spans: &[(u64, u32)],
        data_len: usize,
        fingerprints: bool,
        rank_bits: u32,
    ) -> Option<Self> {
        let min_len = spans.iter().map(|s| s.1).min()?;
        // One bit at least, so that no entry is empty: with every field zero bits wide, as one
        // key alone would have them, the eight-byte read would start where the padding ends.
        let start_bits = (64 - spans.iter().map(|s| s.0).max()?.leading_zeros()).max(1);
        let need = need_bits(spans.iter().map(|s| s.1), min_len);
        Self::from_need(
            &need,
            spans.len(),
            min_len,
            start_bits,
            data_len,
            fingerprints,
            rank_bits,
        )
    }

    /// The shape over `n` entries whose length fields need what `need` counts, starting below
    /// `2^start_bits`, with a rank field of `rank_bits` above the start.
    fn from_need(
        need: &[usize; 34],
        n: usize,
        min_len: u32,
        start_bits: u32,
        data_len: usize,
        fingerprints: bool,
        rank_bits: u32,
    ) -> Option<Self> {
        let widest = (1..need.len()).rev().find(|&b| need[b] > 0)?;
        let mut best: Option<Self> = None;
        let mut escaped: usize = need.iter().sum();
        for len_bits in 0..=widest as u32 {
            // Zero bits hold one length and no escape: only for keys all of one length.
            escaped -= need[len_bits as usize];
            let escaped = if len_bits == 0 {
                if widest > 1 {
                    continue;
                }
                0
            } else {
                escaped
            };
            let width = start_bits + len_bits + rank_bits;
            if width > MAX_WIDTH {
                continue;
            }
            let entries = usize::try_from((n as u64 * u64::from(width)).div_ceil(8)).ok()?;
            let tail = if escaped > 0 {
                escaped * SLOT_LEN + TRAILER
            } else {
                0
            };
            let bytes = (HEADER + PARAMS + PAD)
                .checked_add(if fingerprints { n } else { 0 })?
                .checked_add(entries)?
                .checked_add(data_len)?
                .checked_add(tail)?;
            if best.as_ref().is_none_or(|b| bytes < b.bytes) {
                best = Some(Self {
                    min_len,
                    len_bits,
                    start_bits,
                    width,
                    escaped,
                    bytes,
                });
            }
        }
        best
    }
}

/// Whether a merge of `keys` is sure enough to lose to a blocked arena of `blocked` bytes to be
/// left out: on the key sets it loses on, it is most of a build's instructions and its peak memory.
///
/// A key that is a proper prefix of the next costs the merge nothing, and those are counted exactly.
/// The rest of the saving, keys inside others and overlaps, is read from merges of every 32nd, 16th
/// and 8th slot, which the perfect hash makes uniform draws. Per key that rest grows with the rate
/// `r` of the draw: a saving between one pair of keys shows only when both are drawn, so linearly
/// in `r`, and one that any of many keys can give shows at any `r`. So the draws at `1/8` and
/// `1/16` are carried to `r = 1` along a line, `A + B r`, which reads high where the saving
/// saturates and on the mark where it does not, and an eighth goes on top for a draw's noise. If
/// that much still does not beat the blocked arena, the merge is left out. If a draw alone reaches
/// `5/9` of the way, it runs at once, for the price of that draw. And since the rest grows no faster
/// than `r`, the first draw times 32, with the same eighth on top, is as much as the key set can
/// hold: if that does not beat the blocked arena either, the other two draws have nothing to add.
///
/// `false` costs the build the draws and changes no byte. `true` on a key set the merge would have
/// won keeps the blocked arena, not one that grew. That takes a saving the draws do not hold: few
/// pairs of long keys, one key holding every other. Those are held out by
/// [`long_keys_hold_too_much`].
fn merge_cannot_win<S: AsRef<str>>(
    keys: &[S],
    order: &[u32],
    lens: &[u32],
    data_len: usize,
    fingerprints: bool,
    rank_bits: u32,
    blocked: usize,
) -> bool {
    let n = keys.len();
    if n < PREFLIGHT_KEYS || long_keys_hold_too_much(lens, data_len) {
        return false;
    }
    let (Some(&shortest), Some(&longest)) = (lens.iter().min(), lens.iter().max()) else {
        return false;
    };
    let contained = prefix_contained_bytes(keys.iter().map(AsRef::as_ref));
    let need = need_bits(lens.iter().copied(), shortest);
    let wins_with = |rest: u64| {
        let data = (data_len as u64).saturating_sub(contained + rest);
        let start_bits = (64 - data.saturating_sub(u64::from(longest)).leading_zeros()).max(1);
        MergedShape::from_need(
            &need,
            n,
            shortest,
            start_bits,
            data as usize,
            fingerprints,
            rank_bits,
        )
        .is_none_or(|shape| shape.bytes < blocked)
    };
    // The thirtysecond settles a key set the merge wins for a seventh of the work, so it goes alone.
    // The other two take six sevenths of the work on the key sets it loses, and go together: both
    // must come back unpromising for the answer to be `true`, so whichever ends the other changes
    // no byte, the answer reading the same two numbers in any order the threads ran in.
    let stop = AtomicBool::new(false);
    let unpromising = |draw: &[&str], every| {
        let rest = rest_of_draw(draw, every, &stop).filter(|&rest| !wins_with(rest * 9 / 5));
        if rest.is_none() {
            stop.store(true, Relaxed);
        }
        rest
    };
    let Some(thirtysecond) = unpromising(&draw_of(keys, order, 32), 32) else {
        return false;
    };
    if !wins_with(thirtysecond * 32 + thirtysecond * 4) {
        return true;
    }
    let (draw_16, draw_8) = (draw_of(keys, order, 16), draw_of(keys, order, 8));
    let (mut sixteenth, mut eighth) = (None, None);
    std::thread::scope(|scope| {
        scope.spawn(|| sixteenth = unpromising(&draw_16, 16));
        eighth = unpromising(&draw_8, 8);
    });
    let (Some(sixteenth), Some(eighth)) = (sixteenth, eighth) else {
        return false;
    };
    let line = eighth + 14 * eighth.saturating_sub(sixteenth);
    !wins_with(line + line / 8)
}

/// Below this many keys [`merge_cannot_win`] does not ask: the merge is cheap in absolute terms and
/// the draws are thin.
const PREFLIGHT_KEYS: usize = if cfg!(test) { 1 << 12 } else { 1 << 19 };

/// Whether the keys over 16 times the mean length hold more than one byte in 16: then a handful
/// of them, drawn or not, decide what a draw reads.
fn long_keys_hold_too_much(lens: &[u32], data_len: usize) -> bool {
    let long = 16 * (data_len / lens.len()) as u64;
    let held: u64 = lens
        .iter()
        .map(|&len| u64::from(len))
        .filter(|&len| len > long)
        .sum();
    held > data_len as u64 / 16
}

/// The bytes of the keys, sorted and distinct, that are a proper prefix of the key after them.
fn prefix_contained_bytes<'a>(mut keys: impl Iterator<Item = &'a str>) -> u64 {
    let Some(mut before) = keys.next() else {
        return 0;
    };
    let mut bytes = 0;
    for key in keys {
        if key.as_bytes().starts_with(before.as_bytes()) {
            bytes += before.len() as u64;
        }
        before = key;
    }
    bytes
}

/// Every `every`-th slot's key, sorted as `keys` are. On the caller's thread, since `keys` need not
/// be `Sync` and the strings they lend are.
fn draw_of<'a, S: AsRef<str>>(keys: &'a [S], order: &[u32], every: usize) -> Vec<&'a str> {
    let mut picked: Vec<u32> = order.iter().step_by(every).copied().collect();
    picked.sort_unstable();
    picked.iter().map(|&k| keys[k as usize].as_ref()).collect()
}

/// What a merge saves on a draw of every `every`-th key beyond its prefix-contained keys, scaled to
/// the whole set. `None` when the draw cannot be merged, or `stop` is set before it is.
fn rest_of_draw(draw: &[&str], every: usize, stop: &AtomicBool) -> Option<u64> {
    let slots: Vec<u32> = (0..draw.len() as u32).collect();
    let merged = crate::superstring::merge_len(draw, &slots, stop)?;
    let bytes: u64 = draw.iter().map(|key| key.len() as u64).sum();
    let free = bytes - prefix_contained_bytes(draw.iter().copied());
    Some((free - merged as u64) * every as u64)
}

/// `need[b]`: the lengths whose excess past `min_len` takes a field of `b` bits at least, all ones
/// being the escape — the bit length of the excess plus one.
fn need_bits(lens: impl Iterator<Item = u32>, min_len: u32) -> [usize; 34] {
    let mut need = [0usize; 34];
    for len in lens {
        need[(64 - (u64::from(len - min_len) + 1).leading_zeros()) as usize] += 1;
    }
    need
}

/// What [`StringArena::build_cheapest`] would spend, without fingerprints, on `n` keys of
/// `data_len` bytes whose lengths are distributed as `lens`, a uniform draw of them: the merged
/// layout over a superstring of `merged_len` bytes if it is the smaller, else the blocked one,
/// whose index costs `blocked_index` bytes beyond the keys. For an estimate: the draw stands for
/// the corpus, so the counts it gives each length field are scaled to `n`.
pub(crate) fn priced(
    lens: &[u32],
    n: usize,
    data_len: usize,
    merged_len: usize,
    blocked_index: usize,
) -> usize {
    let blocked = blocked_index.saturating_add(data_len);
    let Some(min_len) = lens.iter().copied().min() else {
        return blocked;
    };
    let scale = n as f64 / lens.len() as f64;
    let mut need = need_bits(lens.iter().copied(), min_len);
    for count in &mut need {
        *count = (*count as f64 * scale).round() as usize;
    }
    // The last key starts at most its own length before the end.
    let last_start = merged_len.saturating_sub(min_len as usize);
    let start_bits = (usize::BITS - last_start.leading_zeros()).max(1);
    match MergedShape::from_need(&need, n, min_len, start_bits, merged_len, false, 0) {
        Some(shape) if shape.bytes < blocked => shape.bytes,
        _ => blocked,
    }
}

/// The bytes the blocked layout's index takes over `lens`, beyond the keys themselves; `None`
/// past what a blocked arena can address.
pub(crate) fn blocked_index_len(lens: &[u32]) -> Option<usize> {
    let data_len = lens.iter().map(|&l| l as usize).sum();
    blocked_len(lens, data_len, false, NARROW_LIMIT)?.checked_sub(data_len)
}

/// Write a merged arena: header, packed entries and their padding, the superstring, and the
/// overflow table with its trailer when some length escapes. `ranks`, one a slot, go above each
/// entry's start, in the field `shape` has for them.
fn lay_out_merged(
    data: Vec<u8>,
    spans: &[(u64, u32)],
    fps: Option<&[u8]>,
    ranks: Option<&[u32]>,
    shape: &MergedShape,
) -> Vec<u8> {
    let tag = tag_with(MERGED, fps.is_some()) | if shape.escaped > 0 { OVERFLOW } else { 0 };
    let mut blob = Vec::with_capacity(shape.bytes - data.len());
    blob.extend_from_slice(&(spans.len() as u64 + 1).to_le_bytes());
    blob.push(tag);
    blob.extend_from_slice(&shape.min_len.to_le_bytes());
    blob.extend_from_slice(&[shape.len_bits as u8, shape.start_bits as u8]);
    blob.extend_from_slice(&(data.len() as u64).to_le_bytes());
    if let Some(fps) = fps {
        blob.extend_from_slice(fps);
    }
    let escape = (1u64 << shape.len_bits) - 1;
    let mut overflow = Vec::with_capacity(shape.escaped * SLOT_LEN + TRAILER);
    let (mut acc, mut filled) = (0u128, 0u32);
    for (slot, &(start, len)) in spans.iter().enumerate() {
        let excess = u64::from(len - shape.min_len);
        let field = if shape.len_bits > 0 && excess >= escape {
            overflow.extend_from_slice(&(slot as u32).to_le_bytes());
            overflow.extend_from_slice(&len.to_le_bytes());
            escape
        } else {
            excess
        };
        let rank = ranks.map_or(0, |r| u64::from(r[slot]));
        let entry = field | start << shape.len_bits | rank << (shape.len_bits + shape.start_bits);
        acc |= u128::from(entry) << filled;
        filled += shape.width;
        while filled >= 8 {
            blob.push(acc as u8);
            acc >>= 8;
            filled -= 8;
        }
    }
    if filled > 0 {
        blob.push(acc as u8);
    }
    blob.resize(blob.len() + PAD, 0);
    // The superstring moves back inside its own allocation, where a second copy of it would set
    // the build's peak on a corpus that merges little.
    let (front, data_len) = (blob, data.len());
    let mut blob = data;
    blob.reserve_exact(shape.bytes - data_len);
    move_data(&mut blob, 0, data_len, front.len());
    blob[..front.len()].copy_from_slice(&front);
    if shape.escaped > 0 {
        let len = overflow.len() as u64;
        overflow.extend_from_slice(&len.to_le_bytes());
        blob.extend_from_slice(&overflow);
    }
    debug_assert_eq!(blob.len(), shape.bytes);
    blob
}

fn write_head(blob: &mut [u8], n: usize, tag: u8) {
    blob[..8].copy_from_slice(&((n as u64) + 1).to_le_bytes());
    blob[8] = tag;
}

/// Move the data region from `from` to `to`, growing or shrinking the buffer to match. The bytes
/// vacated are the offset structure's, and every one of them is written before the arena is read.
fn move_data(blob: &mut Vec<u8>, from: usize, data_len: usize, to: usize) {
    if to > from {
        blob.resize(to + data_len, 0);
    }
    blob.copy_within(from..from + data_len, to);
    blob.truncate(to + data_len);
}

/// Fill an already-sized offset structure from the lengths it was sized for, and from the
/// fingerprints when the tag carries them; returns the tail to write behind the data — the
/// overflow table and its trailer under a tag with [`OVERFLOW`], nothing otherwise. Slots past
/// `n` in the last block repeat that block's total, so a read past the end sees an empty span
/// rather than an inverted one, and carry a zero fingerprint: every header byte is written,
/// because a widening leaves stale data bytes where the wider header now is.
fn write_offsets(blob: &mut [u8], tag: u8, lens: &[u32], fps: Option<&[u8]>) -> Vec<u8> {
    let g = split(tag);
    debug_assert_eq!(fps.is_some(), g.fp == 1);
    let (b, width, most) = match g.layout {
        BLOCK_U8 => (B_U8, 1usize, u64::from(u8::MAX)),
        BLOCK_U16 => (B_U16, 2usize, u64::from(u16::MAX)),
        w => {
            let width = w as usize;
            let mut at = 0u64;
            write_offset(blob, HEADER, width, 0);
            for (i, &l) in lens.iter().enumerate() {
                at += l as u64;
                write_offset(blob, HEADER + (i + 1) * width, width, at);
            }
            if let Some(fps) = fps {
                let row = HEADER + (lens.len() + 1) * width;
                blob[row..row + fps.len()].copy_from_slice(fps);
            }
            return Vec::new();
        }
    };
    let mut overflow = Vec::new();
    let mut base = 0u64;
    for (j, chunk) in lens.chunks(b).enumerate() {
        let at = HEADER + j * block_bytes(b, width, g.base, g.fp);
        blob[at..at + g.base].copy_from_slice(&base.to_le_bytes()[..g.base]);
        let row = at + g.base;
        let total: u64 = chunk.iter().map(|&l| u64::from(l)).sum();
        if total > most {
            debug_assert!(tag & OVERFLOW != 0);
            let index = (overflow.len() / ((b + 1) * g.base)) as u64;
            blob[row..row + width].fill(0xFF);
            blob[row + width..row + width + g.base].copy_from_slice(&index.to_le_bytes()[..g.base]);
            blob[row + width + g.base..row + (b + 1) * width].fill(0);
            let mut off = 0u64;
            for k in 0..=b {
                overflow.extend_from_slice(&off.to_le_bytes()[..g.base]);
                off += u64::from(chunk.get(k).copied().unwrap_or(0));
            }
        } else {
            let mut off = 0u32;
            for k in 0..=b {
                let p = row + k * width;
                match width {
                    1 => blob[p] = off as u8,
                    _ => blob[p..p + 2].copy_from_slice(&(off as u16).to_le_bytes()),
                }
                off += chunk.get(k).copied().unwrap_or(0);
            }
        }
        if let Some(fps) = fps {
            let row = row + (b + 1) * width;
            for k in 0..b {
                blob[row + k] = fps.get(j * b + k).copied().unwrap_or(0);
            }
        }
        base += total;
    }
    if tag & OVERFLOW != 0 {
        let len = overflow.len() as u64;
        overflow.extend_from_slice(&len.to_le_bytes());
    }
    overflow
}

/// Write one offset of a flat table's width, into the table the caller has already reserved, so an
/// out-of-range `at` is a bug in this file.
fn write_offset(bytes: &mut [u8], at: usize, width: usize, off: u64) {
    match width {
        NARROW => bytes[at..at + NARROW].copy_from_slice(&(off as u32).to_le_bytes()),
        _ => bytes[at..at + WIDE].copy_from_slice(&off.to_le_bytes()),
    }
}

fn read_offset(bytes: &[u8], at: usize, width: usize) -> Result<u64, IndexError> {
    let end = at
        .checked_add(width)
        .ok_or(IndexError::Format("arena: offset overflow"))?;
    let slice = bytes
        .get(at..end)
        .ok_or(IndexError::Format("arena: unexpected end of buffer"))?;
    Ok(match width {
        NARROW => u32::from_le_bytes(slice.try_into().unwrap()) as u64,
        _ => u64::from_le_bytes(slice.try_into().unwrap()),
    })
}

fn read_u64(bytes: &[u8], at: usize) -> Result<u64, IndexError> {
    read_offset(bytes, at, WIDE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The block header a corpus of two short keys produces, byte for byte. The serialised layout
    /// is a format, not an implementation detail: every blob any released version wrote is parsed
    /// by [`from_shared`](StringArena::from_shared), so a build that quietly changed a byte would
    /// break `load` on existing files.
    #[test]
    fn small_arenas_use_one_byte_cumulative_offsets() {
        let arena = StringArena::build(["apple", "banana"]);
        assert_eq!(arena.tag(), BLOCK_U8);
        let mut want = Vec::new();
        want.extend_from_slice(&3u64.to_le_bytes()); // n_off = 2 keys + 1
        want.push(BLOCK_U8);
        want.extend_from_slice(&0u32.to_le_bytes()); // the one block's base
        want.extend_from_slice(&[0, 5, 11]); // and its cumulative offsets,
        want.extend_from_slice(&[11; 14]); // padded past the end with the block total
        want.extend_from_slice(b"applebanana");
        assert_eq!(arena.to_bytes(), want);
        assert_eq!(want.len(), HEADER + block_bytes(B_U8, 1, NARROW, 0) + 11);
    }

    #[test]
    fn build_get_and_roundtrip() {
        let arena = StringArena::build(["apple", "banana", "", "cherry"]);
        assert_eq!(arena.len(), 4);
        assert_eq!(arena.get(0), Some("apple"));
        assert_eq!(arena.get(2), Some("")); // empty string is a valid entry
        assert_eq!(arena.get(3), Some("cherry"));
        assert_eq!(arena.get(4), None); // out of range
        let restored = StringArena::from_bytes(&arena.to_bytes()).unwrap();
        assert_eq!(restored.len(), 4);
        assert_eq!(restored.get(1), Some("banana"));
    }

    #[test]
    fn empty_arena_roundtrips() {
        let arena = StringArena::build(Vec::<&str>::new());
        assert_eq!(arena.len(), 0);
        assert_eq!(arena.get(0), None);
        assert_eq!(arena.to_bytes().len(), HEADER); // no blocks at all
        assert_eq!(StringArena::from_bytes(&arena.to_bytes()).unwrap().len(), 0);
    }

    /// Every key in a blocked layout is addressed off its own block's base, so the arithmetic is
    /// only exercised by a corpus that crosses one. 16 keys fill a block exactly, 17 start a
    /// second, and the block-relative offset of key 16 is 0 while its absolute one is not.
    #[test]
    fn keys_are_read_across_block_boundaries() {
        for n in [15usize, 16, 17, 33] {
            let keys: Vec<String> = (0..n).map(|i| format!("k{i}")).collect();
            let arena = StringArena::build(&keys);
            assert_eq!(arena.tag(), BLOCK_U8, "n={n}");
            assert_eq!(
                arena.to_bytes().len(),
                HEADER
                    + n.div_ceil(B_U8) * block_bytes(B_U8, 1, NARROW, 0)
                    + keys.iter().map(String::len).sum::<usize>(),
                "n={n}"
            );
            for (i, key) in keys.iter().enumerate() {
                assert_eq!(arena.get(i), Some(key.as_str()), "n={n}, key {i}");
            }
            assert_eq!(arena.get(n), None, "n={n}");
        }
    }

    /// An empty entry between two others, at each end, and on both sides of a block boundary: a
    /// zero-length key is the case where two consecutive offsets are equal, which is where an
    /// off-by-one in the fill loop shows up.
    #[test]
    fn empty_keys_keep_their_slots() {
        let arena = StringArena::build(["", "a", "", "bc", ""]);
        assert_eq!(arena.len(), 5);
        let got: Vec<Option<&str>> = (0..6).map(|i| arena.get(i)).collect();
        assert_eq!(
            got,
            [Some(""), Some("a"), Some(""), Some("bc"), Some(""), None]
        );

        let mut keys: Vec<String> = (0..20).map(|i| format!("k{i}")).collect();
        keys[15] = String::new(); // last slot of block 0
        keys[16] = String::new(); // first slot of block 1
        let arena = StringArena::build(&keys);
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(arena.get(i), Some(key.as_str()), "key {i}");
        }
    }

    /// The totals a caller passes to `build_exact` are a shortcut, not a promise: whatever they
    /// say, the arena must come out exactly as `build` would have derived it. A count that is too
    /// small is caught mid-fill, one that is too large at the end, and a byte total that is merely
    /// wrong only mis-sizes the initial allocation. A hint above 4 GiB is *not* exercised here:
    /// the buffer is reserved from the hint, and a test that asks for 4 GiB of address space fails
    /// on the first machine without overcommit; the layouts it selects are reached by injecting
    /// the limit instead.
    #[test]
    fn a_wrong_hint_never_changes_the_arena() {
        let items = ["apple", "banana", "", "cherry"]; // 17 bytes over 4 strings
        let want = StringArena::build(items).to_bytes();
        for (n, data_len) in [(4, 17), (3, 17), (5, 17), (0, 0), (4, 0), (4, 999)] {
            let got = StringArena::build_exact(items, n, data_len, None);
            assert_eq!(got.to_bytes(), want, "hint n={n}, data_len={data_len}");
            assert_eq!(got.get(3), Some("cherry"));
        }
    }

    /// Two hundred 20-byte keys span 320 bytes per block of 16, so the one-byte offsets describe
    /// no block and the build re-lays to `0x12` — the case the optimistic first pass exists to
    /// make cheap, and the one that must not corrupt the data it has already written. Forty of
    /// them are cheaper as a flat table (164 bytes against a 518-byte block) and take it.
    #[test]
    fn a_corpus_of_long_keys_widens_to_two_byte_offsets() {
        let keys: Vec<String> = (0..200).map(|i| format!("{i:020}")).collect();
        let arena = StringArena::build(&keys);
        assert_eq!(arena.tag(), BLOCK_U16);
        assert_eq!(
            arena.to_bytes().len(),
            HEADER + block_bytes(B_U16, 2, NARROW, 0) + 4000 // one block of 256 slots, 200 used
        );
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(arena.get(i), Some(key.as_str()), "key {i}");
        }
        let restored = StringArena::from_bytes(&arena.to_bytes()).unwrap();
        assert_eq!(restored.get(199).unwrap(), keys[199]);
        assert_eq!(restored.get(200), None);

        let few = StringArena::build(&keys[..40]);
        assert_eq!(few.tag(), NARROW as u8);
        assert_eq!(few.to_bytes().len(), HEADER + 41 * NARROW + 800);
        assert_eq!(few.get(39), Some(keys[39].as_str()));
    }

    /// One long key among short ones costs its block an overflow entry — 17 base-wide offsets
    /// behind the data, an all-ones first offset and the entry's index where the block's offsets
    /// were — not the whole arena a wider layout. Read back through the block, through
    /// `from_bytes`, with fingerprints, and through the prefix `build_to_file` lays out.
    #[test]
    fn one_long_key_costs_an_overflow_entry_not_a_layout() {
        let mut keys: Vec<String> = (0..1000).map(|i| format!("k{i}")).collect();
        keys[500] = "x".repeat(10_000);
        let n = keys.len();
        let data_len: usize = keys.iter().map(String::len).sum();
        let fps: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
        for fp in [None, Some(&fps[..])] {
            let arena = StringArena::build_exact(&keys, n, data_len, fp);
            let want_tag = tag_with(BLOCK_U8 | OVERFLOW, fp.is_some());
            assert_eq!(arena.tag(), want_tag);
            let blocks = n.div_ceil(B_U8);
            assert_eq!(
                arena.to_bytes().len(),
                HEADER
                    + blocks * block_bytes(B_U8, 1, NARROW, fp.map_or(0, |_| 1))
                    + data_len
                    + (B_U8 + 1) * NARROW
                    + TRAILER
            );
            for (i, key) in keys.iter().enumerate() {
                assert_eq!(arena.get(i), Some(key.as_str()), "{want_tag:#x} key {i}");
                if let Some(fps) = fp {
                    assert_eq!(arena.get_matching(i, fps[i]), Some(key.as_str()));
                    assert_eq!(arena.get_matching(i, fps[i] ^ 1), None);
                }
            }
            assert_eq!(arena.get(n), None);
            let restored = StringArena::from_bytes(&arena.to_bytes()).unwrap();
            assert_eq!(restored.tag(), want_tag);
            assert_eq!(restored.get(500), Some(keys[500].as_str()));
            assert_eq!(restored.get(511), Some(keys[511].as_str()));
            #[cfg(feature = "mmap")]
            {
                let lens: Vec<u32> = keys.iter().map(|k| k.len() as u32).collect();
                let (prefix, len, tag, tail) = StringArena::prefix_for_lengths(&lens, fp);
                assert_eq!((len, tag), (data_len, want_tag));
                let bytes = arena.to_bytes();
                assert_eq!(prefix[..], bytes[..prefix.len()]);
                assert_eq!(tail[..], bytes[bytes.len() - tail.len()..]);
                for (i, key) in keys.iter().enumerate() {
                    let (lo, hi) = StringArena::span_at(&prefix, &tail, tag, i);
                    assert_eq!((hi - lo) as usize, key.len(), "{want_tag:#x} key {i}");
                }
            }
        }
    }

    /// The overflow layout byte for byte, so the reader is pinned independently of the writer: the
    /// block keeps its base and its stride, its first offset is all ones and the entry's index
    /// follows; the entry behind the data holds the 17 cumulative offsets as `u32`s, padded with
    /// the block's total like any block; the trailer says how long the table is. Thirty-two keys,
    /// because with fewer the flat table is cheaper than a block and an entry.
    #[test]
    fn an_overflowing_block_is_marked_in_its_first_offset() {
        let long = "x".repeat(300);
        let mut keys = vec!["ab", long.as_str(), "c"];
        keys.extend(std::iter::repeat_n("d", 29));
        let arena = StringArena::build(&keys);
        assert_eq!(arena.tag(), BLOCK_U8 | OVERFLOW);
        let mut want = Vec::new();
        want.extend_from_slice(&33u64.to_le_bytes());
        want.push(BLOCK_U8 | OVERFLOW);
        want.extend_from_slice(&0u32.to_le_bytes()); // block 0: base
        want.push(0xFF); // the marker
        want.extend_from_slice(&0u32.to_le_bytes()); // the entry's index
        want.extend_from_slice(&[0; 12]); // the rest of the offset row
        want.extend_from_slice(&316u32.to_le_bytes()); // block 1: base
        want.extend(0..=16u8); // sixteen one-byte keys
        want.extend_from_slice(b"ab");
        want.extend_from_slice(long.as_bytes());
        want.extend_from_slice(b"c");
        want.extend_from_slice(&[b'd'; 29]);
        for off in [0u32, 2, 302].into_iter().chain(303..=316) {
            want.extend_from_slice(&off.to_le_bytes());
        }
        want.extend_from_slice(&68u64.to_le_bytes());
        assert_eq!(arena.to_bytes(), want);
        assert_eq!(arena.get(0), Some("ab"));
        assert_eq!(arena.get(1), Some(long.as_str()));
        assert_eq!(arena.get(2), Some("c"));
        assert_eq!(arena.get(15), Some("d"));
        assert_eq!(arena.get(16), Some("d"));
        assert_eq!(arena.get(31), Some("d"));
        assert_eq!(arena.get(32), None);
    }

    /// An overflow table is validated at load like the offset structure: the trailer must be
    /// there, the length it names must fit behind the data in whole entries, an index past the
    /// table reads as no key, a marker in an arena whose tag has no table is corrupt, and a flat
    /// table never has one.
    #[test]
    fn an_overflow_table_is_validated_like_the_offsets() {
        let long = "x".repeat(300);
        let mut keys = vec!["ab", long.as_str(), "c"];
        keys.extend(std::iter::repeat_n("d", 29));
        let good = StringArena::build(&keys).to_bytes();
        assert_eq!(good[8], BLOCK_U8 | OVERFLOW);
        let data_start = HEADER + 2 * block_bytes(B_U8, 1, NARROW, 0);
        let err = |blob: &[u8]| StringArena::from_bytes(blob).unwrap_err().to_string();
        assert!(err(&good[..data_start + 3]).contains("truncated overflow table"));
        let mut bad = good.clone();
        let trailer = bad.len() - TRAILER;
        bad[trailer..].copy_from_slice(&67u64.to_le_bytes());
        assert!(err(&bad).contains("overflow table does not fit"));
        bad[trailer..].copy_from_slice(&(good.len() as u64).to_le_bytes());
        assert!(err(&bad).contains("overflow table does not fit"));
        // An index past the only entry: the block's keys are unreadable, and the first key is
        // one of them.
        let mut bad = good.clone();
        bad[HEADER + NARROW + 1] = 1;
        assert!(err(&bad).contains("unreadable first offset"));
        // The marker without the table: no tag bit, so the table is empty and the block corrupt.
        let mut bad = good.clone();
        bad[8] = BLOCK_U8;
        assert!(StringArena::from_bytes(&bad).is_err());
        let mut flat = Vec::new();
        flat.extend_from_slice(&3u64.to_le_bytes());
        flat.push(NARROW as u8 | OVERFLOW);
        for o in [0u32, 5, 11] {
            flat.extend_from_slice(&o.to_le_bytes());
        }
        flat.extend_from_slice(b"applebanana");
        assert!(err(&flat).contains("unknown offset encoding"));
    }

    /// A key longer than 65 535 bytes overflows a block of 256 as well, and for two keys the flat
    /// table is the cheapest of what is left: 12 bytes against a block and its entry. The same
    /// corpus through `build_exact` with a true hint and a false one, because the widening happens
    /// after the hint has already sized the buffer.
    #[test]
    fn a_key_too_long_for_any_block_falls_back_to_the_flat_table() {
        let long = "x".repeat(70_000);
        let items = [long.as_str(), "tail"];
        let arena = StringArena::build(items);
        assert_eq!(arena.tag(), NARROW as u8);
        assert_eq!(arena.to_bytes().len(), HEADER + 3 * NARROW + 70_004);
        assert_eq!(arena.get(0), Some(long.as_str()));
        assert_eq!(arena.get(1), Some("tail"));
        for (n, data_len) in [(2, 70_004), (2, 0), (9, 70_004)] {
            assert_eq!(
                StringArena::build_exact(items, n, data_len, None).to_bytes(),
                arena.to_bytes(),
                "hint n={n}, data_len={data_len}"
            );
        }
    }

    /// The wide path cannot be reached by building a >4 GiB arena in a test, so drive it through
    /// the parser: a hand-written wide blob must load and read back identically. The narrow flat
    /// blob beside it is what every arena written before 1.1 looks like.
    #[test]
    fn flat_offsets_round_trip() {
        for width in [NARROW, WIDE] {
            let mut blob = Vec::new();
            blob.extend_from_slice(&3u64.to_le_bytes());
            blob.push(width as u8);
            for o in [0u64, 5, 11] {
                blob.extend_from_slice(&o.to_le_bytes()[..width]);
            }
            blob.extend_from_slice(b"applebanana");
            let arena = StringArena::from_bytes(&blob).unwrap();
            assert_eq!(arena.tag(), width as u8);
            assert_eq!(arena.get(0), Some("apple"));
            assert_eq!(arena.get(1), Some("banana"));
            assert_eq!(arena.get(2), None);
        }
    }

    /// A hand-written `0x12` blob, so the reader is pinned independently of the writer that
    /// normally produces one.
    #[test]
    fn two_byte_blocks_round_trip() {
        let mut blob = Vec::new();
        blob.extend_from_slice(&3u64.to_le_bytes());
        blob.push(BLOCK_U16);
        blob.extend_from_slice(&0u32.to_le_bytes());
        for off in [0u16, 5, 11] {
            blob.extend_from_slice(&off.to_le_bytes());
        }
        blob.resize(HEADER + block_bytes(B_U16, 2, NARROW, 0), 11); // padded with the block total, as the writer does
        blob.extend_from_slice(b"applebanana");
        let arena = StringArena::from_bytes(&blob).unwrap();
        assert_eq!(arena.get(0), Some("apple"));
        assert_eq!(arena.get(1), Some("banana"));
        assert_eq!(arena.get(2), None);
    }

    /// `str_at` takes a key of plain ASCII without the validator, and that way out must be no wider
    /// than the key: one byte above 0x7F, wherever the key lies and however long it is, goes to the
    /// validator, which refuses what is not UTF-8 and keeps what is.
    #[test]
    fn a_stored_key_is_validated_at_every_position_length_and_alignment() {
        let second_key = |lead: usize, key: &[u8]| {
            let mut blob = Vec::new();
            blob.extend_from_slice(&3u64.to_le_bytes());
            blob.push(NARROW as u8);
            for o in [0, lead, lead + key.len()] {
                blob.extend_from_slice(&(o as u32).to_le_bytes());
            }
            blob.resize(blob.len() + lead, b'-');
            blob.extend_from_slice(key);
            StringArena::from_bytes(&blob).unwrap()
        };
        // Under Miri, every branch of `all_ascii` up to two 16-byte chunks and a tail: all 71
        // lengths took the 32-bit run past its 4 GiB of addresses.
        let longest = if cfg!(miri) { 33 } else { 70 };
        for lead in 0..8 {
            for len in 0..=longest {
                let plain = vec![b'a'; len];
                let want = std::str::from_utf8(&plain).unwrap();
                assert_eq!(second_key(lead, &plain).get(1), Some(want));
                for at in 0..len {
                    for byte in [0x80, 0xC3, 0xFF] {
                        let mut bad = plain.clone();
                        bad[at] = byte;
                        assert_eq!(second_key(lead, &bad).get(1), None, "{lead} {len} {at}");
                    }
                    if at + 1 < len {
                        let mut good = plain.clone();
                        good[at..at + 2].copy_from_slice("é".as_bytes());
                        let want = std::str::from_utf8(&good).unwrap();
                        assert_eq!(second_key(lead, &good).get(1), Some(want));
                    }
                }
            }
        }
    }

    #[test]
    fn rejects_corrupt_headers() {
        assert!(StringArena::from_bytes(b"short").is_err()); // < 8-byte header
        let mut good = StringArena::build(["a", "b"]).to_bytes();
        good[0] = 0xff; // absurd offset count → truncated block region
        assert!(StringArena::from_bytes(&good).is_err());

        let mut bad_tag = StringArena::build(["a", "b"]).to_bytes();
        bad_tag[8] = 3; // no such encoding
        assert!(StringArena::from_bytes(&bad_tag).is_err());

        let full = StringArena::build(["a", "b"]).to_bytes();
        assert!(StringArena::from_bytes(&full[..HEADER + 4]).is_err()); // block header cut short

        let mut short_last = full.clone();
        short_last[HEADER + 4 + 2] = 1; // last offset no longer reaches the end of the data
        assert!(StringArena::from_bytes(&short_last).is_err());

        let mut moved_base = full.clone();
        moved_base[HEADER] = 1; // the first key no longer starts the data
        assert!(StringArena::from_bytes(&moved_base).is_err());
    }

    /// An offset pair that runs backwards is in range and passes the two end checks, so it is
    /// caught where it is read: that slot has no key, and no slice is taken from it.
    #[test]
    fn a_backwards_offset_pair_yields_no_key() {
        let mut blob = StringArena::build(["apple", "banana", "cherry"]).to_bytes();
        blob[HEADER + 4 + 2] = 3; // off[2]: 11 → 3, below off[1] = 5
        let arena = StringArena::from_bytes(&blob).unwrap();
        assert_eq!(arena.get(0), Some("apple"));
        assert_eq!(arena.get(1), None);
        assert_eq!(arena.span(1), None);
    }

    /// The fingerprinted layout, byte for byte, beside
    /// [`small_arenas_use_one_byte_cumulative_offsets`]: the same block, then one fingerprint
    /// byte per slot, zero for the padding slots.
    #[test]
    fn fingerprints_follow_the_offsets() {
        let arena = StringArena::build_exact(["apple", "banana"], 2, 11, Some(&[0xA5, 0x5A][..]));
        assert_eq!(arena.tag(), BLOCK_U8 | FP);
        assert!(arena.has_fingerprints());
        let mut want = Vec::new();
        want.extend_from_slice(&3u64.to_le_bytes()); // n_off = 2 keys + 1
        want.push(BLOCK_U8 | FP);
        want.extend_from_slice(&0u32.to_le_bytes()); // the block's base
        want.extend_from_slice(&[0, 5, 11]); // its cumulative offsets, padded as without
        want.extend_from_slice(&[11; 14]); // fingerprints ...
        want.extend_from_slice(&[0xA5, 0x5A]); // ... then the fingerprints, zero past the keys
        want.extend_from_slice(&[0; 14]);
        want.extend_from_slice(b"applebanana");
        assert_eq!(arena.to_bytes(), want);
        assert_eq!(want.len(), HEADER + block_bytes(B_U8, 1, NARROW, 1) + 11);
        assert_eq!(arena.get(0), Some("apple")); // `get` never filters
        assert_eq!(arena.get_matching(0, 0xA5), Some("apple"));
        assert_eq!(arena.get_matching(0, 0xA4), None);
        assert_eq!(arena.get_matching(1, 0x5A), Some("banana"));
        assert_eq!(arena.get_matching(2, 0), None);
        assert_eq!(arena.span_matching(1, 0x5A), arena.span(1));
        assert_eq!(arena.span_matching(1, 0x5B), None);
    }

    /// The filter under every layout the writer produces — one-byte blocks, two-byte blocks, the
    /// flat table — each exactly one byte per slot larger than its plain twin, with the prefix
    /// `build_to_file` lays out for the same lengths identical to the header `build_exact` wrote.
    #[test]
    fn every_layout_stores_and_checks_fingerprints() {
        let long = "x".repeat(70_000);
        let corpora: [(Vec<String>, u8, usize); 3] = [
            (
                (0..40).map(|i| format!("k{i}")).collect(),
                BLOCK_U8,
                3 * B_U8,
            ),
            (
                (0..200).map(|i| format!("{i:020}")).collect(),
                BLOCK_U16,
                B_U16,
            ),
            (vec![long, "tail".into(), String::new()], NARROW as u8, 3),
        ];
        for (keys, kind, extra) in corpora {
            let n = keys.len();
            let fps: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            let data_len = keys.iter().map(String::len).sum();
            let plain = StringArena::build(&keys);
            let arena = StringArena::build_exact(&keys, n, data_len, Some(&fps[..]));
            assert_eq!(plain.tag(), kind);
            assert_eq!(arena.tag(), kind | FP);
            assert_eq!(arena.to_bytes().len(), plain.to_bytes().len() + extra);
            for (i, key) in keys.iter().enumerate() {
                assert_eq!(arena.get(i), Some(key.as_str()), "{kind:#x} key {i}");
                assert_eq!(arena.get_matching(i, fps[i]), Some(key.as_str()));
                assert_eq!(arena.get_matching(i, fps[i] ^ 1), None);
                // Nothing stored, nothing filtered.
                assert_eq!(plain.get_matching(i, fps[i] ^ 1), Some(key.as_str()));
            }
            assert_eq!(arena.get_matching(n, fps[0]), None);
            let restored = StringArena::from_bytes(&arena.to_bytes()).unwrap();
            assert!(restored.has_fingerprints());
            assert_eq!(
                restored.get_matching(n - 1, fps[n - 1]),
                Some(keys[n - 1].as_str())
            );
            #[cfg(feature = "mmap")]
            {
                let lens: Vec<u32> = keys.iter().map(|k| k.len() as u32).collect();
                let (prefix, len, tag, tail) =
                    StringArena::prefix_for_lengths(&lens, Some(&fps[..]));
                assert_eq!((len, tag), (data_len, kind | FP));
                assert_eq!(prefix[..], arena.to_bytes()[..prefix.len()]);
                for (i, key) in keys.iter().enumerate() {
                    let (lo, hi) = StringArena::span_at(&prefix, &tail, tag, i);
                    assert_eq!((hi - lo) as usize, key.len(), "{kind:#x} key {i}");
                }
            }
        }
    }

    /// A wrong count beside fingerprints: the assembly is redone from the iterator's own totals
    /// and the fingerprints stay attached to their strings.
    #[test]
    fn a_wrong_hint_keeps_the_fingerprints() {
        let items = ["apple", "banana", "", "cherry"];
        let fps = [1u8, 2, 3, 4];
        let want = StringArena::build_exact(items, 4, 17, Some(&fps[..])).to_bytes();
        for (n, data_len) in [(3, 17), (5, 17), (4, 0), (4, 999)] {
            let got = StringArena::build_exact(items, n, data_len, Some(&fps[..]));
            assert_eq!(got.to_bytes(), want, "hint n={n}, data_len={data_len}");
            assert_eq!(got.get_matching(3, 4), Some("cherry"));
            assert_eq!(got.get_matching(3, 5), None);
        }
    }

    /// The bit on a layout that does not exist is still an unknown encoding, and a fingerprinted
    /// header cut short is still a truncated one.
    #[test]
    fn a_fingerprinted_header_is_validated_like_a_plain_one() {
        let mut blob =
            StringArena::build_exact(["apple", "banana"], 2, 11, Some(&[1, 2][..])).to_bytes();
        blob[8] = 0x14 | FP;
        assert!(StringArena::from_bytes(&blob).is_err());
        blob[8] = BLOCK_U8 | FP;
        assert!(StringArena::from_bytes(&blob).is_ok());
        blob.truncate(HEADER + 10);
        assert!(StringArena::from_bytes(&blob).is_err());
    }

    /// Past the `u32` limit a block's base is a `u64` and the offsets stay blocked — 1.56 or 2.04
    /// bytes per key where the flat `u64` table cost 8. The limit is injected, so a small arena
    /// takes the layout a 4 GiB one would; a long key among short ones gets an entry of `u64`s,
    /// and two keys of which one passes 64 KiB still get the flat `u64` table.
    #[test]
    fn past_the_narrow_limit_the_bases_widen_and_the_offsets_stay_blocked() {
        let corpora: [(Vec<String>, u8, usize, usize); 2] = [
            (
                (0..40).map(|i| format!("k{i}")).collect(),
                BLOCK_U8,
                B_U8,
                1,
            ),
            (
                (0..200).map(|i| format!("{i:020}")).collect(),
                BLOCK_U16,
                B_U16,
                2,
            ),
        ];
        for (keys, layout, slots, width) in corpora {
            let n = keys.len();
            let data_len: usize = keys.iter().map(String::len).sum();
            let fps: Vec<u8> = (0..n).map(|i| i as u8 ^ 0x5A).collect();
            for fp in [None, Some(&fps[..])] {
                let arena = StringArena::build_exact_limited(&keys, n, data_len, fp, 16);
                let want_tag = tag_with(layout | WIDE_BASE, fp.is_some());
                assert_eq!(arena.tag(), want_tag);
                let blocks = n.div_ceil(slots);
                assert_eq!(
                    arena.to_bytes().len(),
                    HEADER
                        + blocks * block_bytes(slots, width, WIDE, fp.map_or(0, |_| 1))
                        + data_len
                );
                // The same corpus below the limit: `u32` bases, each block 4 bytes shorter.
                let narrow = StringArena::build_exact_limited(&keys, n, data_len, fp, data_len);
                assert_eq!(narrow.tag(), tag_with(layout, fp.is_some()));
                assert_eq!(arena.to_bytes().len(), narrow.to_bytes().len() + 4 * blocks);
                for (i, key) in keys.iter().enumerate() {
                    assert_eq!(arena.get(i), Some(key.as_str()), "{want_tag:#x} key {i}");
                    if let Some(fps) = fp {
                        assert_eq!(arena.get_matching(i, fps[i]), Some(key.as_str()));
                        assert_eq!(arena.get_matching(i, fps[i] ^ 1), None);
                    }
                }
                assert_eq!(arena.get(n), None);
                let restored = StringArena::from_bytes(&arena.to_bytes()).unwrap();
                assert_eq!(restored.tag(), want_tag);
                assert_eq!(restored.get(n - 1), Some(keys[n - 1].as_str()));
                #[cfg(feature = "mmap")]
                {
                    let lens: Vec<u32> = keys.iter().map(|k| k.len() as u32).collect();
                    let (prefix, len, tag, tail) =
                        StringArena::prefix_for_lengths_limited(&lens, fp, 16);
                    assert_eq!((len, tag), (data_len, want_tag));
                    assert_eq!(prefix[..], arena.to_bytes()[..prefix.len()]);
                    for (i, key) in keys.iter().enumerate() {
                        let (lo, hi) = StringArena::span_at(&prefix, &tail, tag, i);
                        assert_eq!((hi - lo) as usize, key.len(), "{want_tag:#x} key {i}");
                    }
                }
            }
        }
        let mut keys: Vec<String> = (0..100).map(|i| format!("k{i}")).collect();
        keys[50] = "x".repeat(300);
        let data_len: usize = keys.iter().map(String::len).sum();
        let arena = StringArena::build_exact_limited(&keys, 100, data_len, None, 16);
        assert_eq!(arena.tag(), BLOCK_U8 | WIDE_BASE | OVERFLOW);
        assert_eq!(
            arena.to_bytes().len(),
            HEADER + 7 * block_bytes(B_U8, 1, WIDE, 0) + data_len + (B_U8 + 1) * WIDE + TRAILER
        );
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(arena.get(i), Some(key.as_str()), "key {i}");
        }
        let long = "x".repeat(70_000);
        let items = [long.as_str(), "tail"];
        let arena = StringArena::build_exact_limited(items, 2, 70_004, None, 16);
        assert_eq!(arena.tag(), WIDE as u8);
        assert_eq!(arena.to_bytes().len(), HEADER + 3 * WIDE + 70_004);
        assert_eq!(arena.get(0), Some(long.as_str()));
        assert_eq!(arena.get(1), Some("tail"));
    }

    /// Keys sorted, slots in sorted order, as `build_cheapest` takes them.
    fn cheapest(keys: &[&str], fps: Option<&[u8]>) -> StringArena {
        let mut sorted = keys.to_vec();
        sorted.sort_unstable();
        let order: Vec<u32> = (0..sorted.len() as u32).collect();
        let data_len = sorted.iter().map(|k| k.len()).sum();
        StringArena::build_cheapest(&sorted, &order, data_len, fps, false)
    }

    /// The merged layout byte for byte. `"ab"` is a prefix of `"abd"` and costs nothing; `"cab"`
    /// ends in the `"ab"` that `"abd"` starts with, so the two share it: the data is `"cabd"`.
    /// Lengths 2, 3, 3 over a minimum of 2 take a two-bit field (all ones would escape), starts
    /// 1, 1, 0 one bit, so each entry is three bits: `field | start << 2` — 4, 5, 1 — packed
    /// least significant first into `0x6C 0x00`, then seven bytes of padding. 36 bytes where the
    /// blocked layout takes 38.
    #[test]
    fn a_merged_arena_is_laid_out_byte_for_byte() {
        let arena = cheapest(&["ab", "abd", "cab"], None);
        assert_eq!(arena.tag(), MERGED);
        let mut want = Vec::new();
        want.extend_from_slice(&4u64.to_le_bytes()); // n_off = 3 keys + 1
        want.push(MERGED);
        want.extend_from_slice(&2u32.to_le_bytes()); // min_len
        want.extend_from_slice(&[2, 1]); // len_bits, start_bits
        want.extend_from_slice(&4u64.to_le_bytes()); // data_len
        want.extend_from_slice(&[0x6C, 0x00]); // 4 | 5 << 3 | 1 << 6
        want.extend_from_slice(&[0; PAD]);
        want.extend_from_slice(b"cabd");
        assert_eq!(arena.to_bytes(), want);
        assert_eq!(
            StringArena::build(["ab", "abd", "cab"]).to_bytes().len(),
            38
        );
        let got: Vec<Option<&str>> = (0..4).map(|i| arena.get(i)).collect();
        assert_eq!(got, [Some("ab"), Some("abd"), Some("cab"), None]);
        let restored = StringArena::from_bytes(&want).unwrap();
        assert_eq!(restored.get(1), Some("abd"));
    }

    /// One key alone has every field zero bits wide but its start's, which is one bit so that the
    /// entry is never empty — the case the property tests found, an empty key whose eight-byte
    /// read began where the padding ended. Laid out without the comparison to the blocked layout,
    /// which one key may find smaller.
    #[test]
    fn a_single_key_merges_into_a_readable_arena() {
        for key in ["", "é", "x"] {
            for fps in [None, Some(&[0x5A][..])] {
                let len = [key.len() as u32];
                let arena = StringArena::merged(&[key], &[0], &len, fps, None, None).unwrap();
                assert_eq!(arena.tag() & !FP, MERGED, "{key:?}");
                let restored = StringArena::from_bytes(&arena.to_bytes()).unwrap();
                assert_eq!((restored.get(0), restored.get(1)), (Some(key), None));
            }
        }
    }

    /// One long key among short overlapping ones: its length escapes to the overflow table rather
    /// than widening every entry, with and without fingerprints — whose filter decides from their
    /// row before the entry is read.
    #[test]
    fn a_long_key_escapes_to_the_overflow_table() {
        let long = "q".repeat(300);
        let mut keys: Vec<String> = (0..200).map(|i| format!("{i:03}")).collect();
        keys.push(long.clone());
        keys.sort_unstable();
        let n = keys.len();
        let order: Vec<u32> = (0..n as u32).rev().collect();
        let data_len = keys.iter().map(String::len).sum();
        let fps: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
        for fp in [None, Some(&fps[..])] {
            let arena = StringArena::build_cheapest(&keys, &order, data_len, fp, false);
            assert_eq!(arena.tag(), tag_with(MERGED | OVERFLOW, fp.is_some()));
            let restored = StringArena::from_bytes(&arena.to_bytes()).unwrap();
            for (slot, &k) in order.iter().enumerate() {
                let key = keys[k as usize].as_str();
                assert_eq!(restored.get(slot), Some(key), "slot {slot}");
                if let Some(fps) = fp {
                    assert_eq!(restored.get_matching(slot, fps[slot]), Some(key));
                    assert_eq!(restored.get_matching(slot, fps[slot] ^ 1), None);
                }
            }
            assert_eq!(restored.get(n), None);
            let bytes = arena.to_bytes();
            let trailer = bytes.len() - TRAILER;
            assert_eq!(read_u64(&bytes, trailer).unwrap(), SLOT_LEN as u64);
        }
    }

    /// The comparison `build_cheapest` makes is only as honest as the size it prices the blocked
    /// layout at: `blocked_len` is the blob `build_exact` writes, to the byte, on every layout it
    /// can pick. And a corpus the merge cannot shrink keeps that blob exactly.
    #[test]
    fn the_blocked_price_is_the_blocked_blob() {
        let long = "x".repeat(70_000);
        let mut overflowing: Vec<String> = (0..1000).map(|i| format!("k{i}")).collect();
        overflowing[500] = "x".repeat(10_000);
        let corpora: [Vec<String>; 4] = [
            (0..40).map(|i| format!("k{i}")).collect(),
            (0..200).map(|i| format!("{i:020}")).collect(),
            vec![long, "tail".into(), String::new()],
            overflowing,
        ];
        for keys in corpora {
            let lens: Vec<u32> = keys.iter().map(|k| k.len() as u32).collect();
            let data_len = keys.iter().map(String::len).sum();
            for fp in [false, true] {
                let fps = fp.then(|| vec![7u8; keys.len()]);
                let built = StringArena::build_exact(&keys, keys.len(), data_len, fps.as_deref());
                assert_eq!(
                    blocked_len(&lens, data_len, fp, NARROW_LIMIT),
                    Some(built.to_bytes().len()),
                    "{:#x}",
                    built.tag()
                );
            }
        }
        // Keys that open with `<` and close with `>` overlap nowhere and hold no other, so an
        // entry per slot costs more than a block's share and the blocked arena stays.
        let mut keys: Vec<String> = (0..5000).map(|i| format!("<{i}>")).collect();
        keys.sort_unstable();
        let order: Vec<u32> = (0..keys.len() as u32).collect();
        let data_len = keys.iter().map(String::len).sum();
        let arena = StringArena::build_cheapest(&keys, &order, data_len, None, false);
        let blocked = StringArena::build_exact(&keys, keys.len(), data_len, None);
        assert_eq!(arena.to_bytes(), blocked.to_bytes());
    }

    /// What `build_cheapest` takes from a build: keys sorted and distinct, with slots by hash, as
    /// the perfect hash hands them over, and their lengths in slot order.
    fn slotted(mut keys: Vec<String>) -> (Vec<String>, Vec<u32>, Vec<u32>, usize) {
        keys.sort_unstable();
        keys.dedup();
        let mut order: Vec<u32> = (0..keys.len() as u32).collect();
        order.sort_by_key(|&k| crate::blob::hash_bytes(keys[k as usize].as_bytes()));
        let lens = order
            .iter()
            .map(|&k| keys[k as usize].len() as u32)
            .collect();
        let data_len = keys.iter().map(String::len).sum();
        (keys, order, lens, data_len)
    }

    /// Whether `merge_cannot_win` leaves the merge out, against the real price of the blocked
    /// layout, and whether the merge would in fact have come out smaller.
    fn preflight(keys: Vec<String>, fingerprints: bool) -> (bool, bool) {
        let (keys, order, lens, data_len) = slotted(keys);
        let blocked = blocked_len(&lens, data_len, fingerprints, NARROW_LIMIT).unwrap();
        let fps = fingerprints.then(|| vec![7u8; keys.len()]);
        let left_out = merge_cannot_win(&keys, &order, &lens, data_len, fingerprints, 0, blocked);
        let wins = StringArena::merged(&keys, &order, &lens, fps.as_deref(), Some(blocked), None)
            .is_some();
        (left_out, wins)
    }

    fn bracketed(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("<{i}>")).collect()
    }

    /// Keys that hold nothing and overlap nowhere lose the merge; the draws say so, with
    /// fingerprints or without, and the blob is the blocked one the merge would have left.
    #[test]
    #[cfg_attr(miri, ignore = "merges thousands of keys")]
    fn a_merge_that_cannot_win_is_left_out_and_the_bytes_stay() {
        for fingerprints in [false, true] {
            assert_eq!(preflight(bracketed(1 << 14), fingerprints), (true, false));
        }
        let (keys, order, _, data_len) = slotted(bracketed(1 << 14));
        let arena = StringArena::build_cheapest(&keys, &order, data_len, None, false);
        let in_slots = order.iter().map(|&k| keys[k as usize].as_str());
        let blocked = StringArena::build_exact(in_slots, keys.len(), data_len, None);
        assert_eq!(arena.to_bytes(), blocked.to_bytes());
    }

    /// Windows of one text overlap in all but a byte: the first draw is already enough.
    #[test]
    #[cfg_attr(miri, ignore = "merges thousands of keys")]
    fn a_merge_that_wins_is_run() {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let text: Vec<u8> = (0..1 << 15)
            .map(|_| {
                x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(23);
                b"acgt"[(x >> 62) as usize]
            })
            .collect();
        let keys: Vec<String> = text
            .windows(24)
            .map(|w| String::from_utf8(w.to_vec()).unwrap())
            .collect();
        assert_eq!(preflight(keys.clone(), false), (false, true));
        let (keys, order, _, data_len) = slotted(keys);
        let arena = StringArena::build_cheapest(&keys, &order, data_len, None, false);
        assert_eq!(arena.tag(), MERGED);
    }

    /// A saving between one pair of keys shows in a draw only where both are drawn, one pair in
    /// 64 at the eighth: the line through the draws has to carry that back to the whole set. Here
    /// every draw alone falls short of the merge's price, and the merge wins by half of it.
    #[test]
    #[cfg_attr(miri, ignore = "merges thousands of keys")]
    fn a_saving_between_pairs_is_carried_to_the_whole_set() {
        let inner = |i: usize| format!("<{i:020}>");
        let mut keys: Vec<String> = (0..1 << 15).map(inner).collect();
        keys.extend((0..1 << 12).map(|i| format!("<x{}y>", inner(i))));
        assert_eq!(preflight(keys, false), (false, true));
    }

    /// Half the keys a proper prefix of another: a draw has none of that saving to read, and the
    /// exact count is what wins it.
    #[test]
    #[cfg_attr(miri, ignore = "merges thousands of keys")]
    fn prefix_contained_keys_are_counted_on_the_whole_set() {
        let mut keys = bracketed(1 << 14);
        keys.extend((0..1 << 14).map(|i| format!("<{i}")));
        assert_eq!(preflight(keys, false), (false, true));
    }

    /// One key holding every other is drawn or not, and a draw that misses it reads nothing:
    /// a set whose long keys hold this much is not asked about.
    #[test]
    #[cfg_attr(miri, ignore = "merges thousands of keys")]
    fn keys_too_long_for_a_draw_to_stand_for_run_the_merge() {
        let mut keys = bracketed(1 << 14);
        keys.push(keys.concat());
        let (_, _, lens, data_len) = slotted(keys.clone());
        assert!(long_keys_hold_too_much(&lens, data_len));
        assert_eq!(preflight(keys, false), (false, true));
        let (_, _, lens, data_len) = slotted(bracketed(1 << 14));
        assert!(!long_keys_hold_too_much(&lens, data_len));
    }

    #[test]
    #[cfg_attr(miri, ignore = "merges thousands of keys")]
    fn a_small_set_is_not_asked_about() {
        let n = PREFLIGHT_KEYS - 1;
        let (left_out, _) = preflight(bracketed(n), false);
        assert!(!left_out);
        let (left_out, _) = preflight(bracketed(n + 1), false);
        assert!(left_out);
    }

    /// Scaled to the whole set, and without what the exact count already has.
    #[test]
    fn the_rest_of_a_draw_leaves_out_the_prefix_contained_keys() {
        let keys = ["ab", "abcd", "bc", "cdx", "y"];
        let go = AtomicBool::new(false);
        let rest = |order, every| rest_of_draw(&draw_of(&keys, order, every), every, &go);
        assert_eq!(rest(&[0, 1, 2, 3, 4], 1), Some(4));
        assert_eq!(rest(&[1, 4, 3, 0, 2], 2), Some(8));
        let stopped = AtomicBool::new(true);
        assert_eq!(
            rest_of_draw(&draw_of(&keys, &[0, 1, 2, 3, 4], 1), 1, &stopped),
            None
        );
    }

    #[test]
    fn prefix_contained_bytes_are_those_of_a_proper_prefix_of_the_next_key() {
        let of = |keys: &[&str]| prefix_contained_bytes(keys.iter().copied());
        assert_eq!(of(&[]), 0);
        assert_eq!(of(&["a"]), 0);
        assert_eq!(of(&["", "a", "ab", "abc", "b", "c"]), 3);
        assert_eq!(of(&["ab", "ac"]), 0);
    }

    /// A merged blob written by hand, so the reader is pinned independently of the writer:
    /// `entries` are already packed values — fingerprint, field, start — `width` bits each.
    fn merged_blob(
        tag: u8,
        (min_len, len_bits, start_bits): (u32, u8, u8),
        entries: &[u64],
        data: &[u8],
        overflow: &[(u32, u32)],
    ) -> Vec<u8> {
        let width = u32::from(start_bits + len_bits);
        let mut blob = Vec::new();
        blob.extend_from_slice(&(entries.len() as u64 + 1).to_le_bytes());
        blob.push(tag);
        blob.extend_from_slice(&min_len.to_le_bytes());
        blob.extend_from_slice(&[len_bits, start_bits]);
        blob.extend_from_slice(&(data.len() as u64).to_le_bytes());
        let mut bits = vec![false; entries.len() * width as usize];
        for (i, &e) in entries.iter().enumerate() {
            for b in 0..width as usize {
                bits[i * width as usize + b] = (e >> b) & 1 == 1;
            }
        }
        for chunk in bits.chunks(8) {
            blob.push(
                chunk
                    .iter()
                    .rev()
                    .fold(0u8, |acc, &b| acc << 1 | u8::from(b)),
            );
        }
        blob.extend_from_slice(&[0; PAD]);
        blob.extend_from_slice(data);
        if tag & OVERFLOW != 0 {
            for &(slot, len) in overflow {
                blob.extend_from_slice(&slot.to_le_bytes());
                blob.extend_from_slice(&len.to_le_bytes());
            }
            blob.extend_from_slice(&((overflow.len() * SLOT_LEN) as u64).to_le_bytes());
        }
        blob
    }

    /// `"aé"`, `"é"`, `"éa"` merge to `"aéa"`: the first and last overlap by `é`, which is a
    /// prefix of the last. The builder's blob is the hand-written one. A load checks the header
    /// alone, as it does for every layout, so a crafted entry loads and is caught where it is
    /// read: its slot answers `None`, and the other slots still answer.
    #[test]
    fn a_crafted_merged_entry_reads_as_no_key() {
        let data = "aéa".as_bytes(); // 61 C3 A9 61: é at 1..3
        // Lengths 3, 2, 3 over 2: a two-bit field; starts 0, 1, 1: one bit; `field | start << 2`.
        let shape = (2, 2, 1);
        let good = merged_blob(MERGED, shape, &[1, 4, 5], data, &[]);
        assert_eq!(cheapest(&["é", "éa", "aé"], None).to_bytes(), good);
        let read = |blob: &[u8]| -> Vec<Option<String>> {
            let arena = StringArena::from_bytes(blob).unwrap();
            (0..4).map(|i| arena.get(i).map(str::to_owned)).collect()
        };
        let keys = |k: [Option<&str>; 3]| -> Vec<Option<String>> {
            k.iter()
                .chain(&[None])
                .map(|k| k.map(str::to_owned))
                .collect()
        };
        assert_eq!(read(&good), keys([Some("aé"), Some("é"), Some("éa")]));
        // Wider starts, so they can point anywhere.
        let wide = (2, 2, 3);
        let at = |field: u64, start: u64| field | start << 2;
        assert_eq!(
            read(&merged_blob(MERGED, wide, &[1, 4, 5], data, &[])),
            keys([Some("aé"), Some("é"), Some("éa")])
        );
        // é from byte 2: its start inside its own encoding.
        let bad = merged_blob(MERGED, wide, &[1, at(0, 2), 5], data, &[]);
        assert_eq!(read(&bad), keys([Some("aé"), None, Some("éa")]));
        // "a" and é's lead byte: an end inside a character.
        let bad = merged_blob(MERGED, wide, &[at(0, 0), 4, 5], data, &[]);
        assert_eq!(read(&bad), keys([None, Some("é"), Some("éa")]));
        // Three bytes from byte 3 of four: past the data, though not past the blob when an
        // overflow table follows it.
        let bad = merged_blob(MERGED, wide, &[1, 4, at(1, 3)], data, &[]);
        assert_eq!(read(&bad), keys([Some("aé"), Some("é"), None]));
        let bad = merged_blob(MERGED | OVERFLOW, wide, &[1, 4, at(1, 3)], data, &[]);
        assert_eq!(read(&bad), keys([Some("aé"), Some("é"), None]));
        // A field of all ones with no overflow table to send it to.
        let bad = merged_blob(MERGED, wide, &[1, at(3, 1), 5], data, &[]);
        assert_eq!(read(&bad), keys([Some("aé"), None, Some("éa")]));
        // The same escape with the table, which names the slot: it reads.
        let escaped = merged_blob(MERGED | OVERFLOW, wide, &[1, at(3, 1), 5], data, &[(1, 2)]);
        assert_eq!(read(&escaped), keys([Some("aé"), Some("é"), Some("éa")]));
        // The table naming another slot: the escaped one has no length.
        let bad = merged_blob(MERGED | OVERFLOW, wide, &[1, at(3, 1), 5], data, &[(2, 2)]);
        assert_eq!(read(&bad), keys([Some("aé"), None, Some("éa")]));
        let err = |blob: Vec<u8>| StringArena::from_bytes(&blob).unwrap_err().to_string();
        // Entries past what one eight-byte read holds, a header cut short, entries cut short.
        let bad = merged_blob(MERGED, (2, 2, 56), &[1, 4, 5], data, &[]);
        assert!(err(bad).contains("too wide"));
        assert!(err(good[..HEADER + 3].to_vec()).contains("truncated merged header"));
        assert!(err(good[..HEADER + PARAMS + 3].to_vec()).contains("truncated offset table"));
        // The wide-base bit means nothing here.
        let mut bad = good.clone();
        bad[8] = MERGED | WIDE_BASE;
        assert!(err(bad).contains("unknown offset encoding"));
    }

    /// An entry of no bits leaves the slot count unbounded by the table, which is then empty for any
    /// count: a fuzzed header claimed some 10¹⁸ slots in 695 bytes, and the load checked them one
    /// by one. And for one key over no data, its eight-byte read would end past the blob.
    #[test]
    fn a_merged_entry_has_a_bit() {
        let refused = |blob: &[u8]| {
            let err = StringArena::from_bytes(blob).unwrap_err().to_string();
            assert!(err.contains("zero-width"), "{err}");
        };
        let one = merged_blob(MERGED, (1, 0, 0), &[0], b"a", &[]);
        refused(&one);
        let empty = merged_blob(MERGED, (0, 0, 0), &[0], b"", &[]);
        assert_eq!(empty.len(), HEADER + PARAMS + PAD);
        refused(&empty);
        let mut many = one;
        // 2^31 keys, a count every target's `usize` holds, so the zero-width check is what refuses
        // it on 32 bits too, not the header's conversion.
        many[..8].copy_from_slice(&((1u64 << 31) + 1).to_le_bytes());
        refused(&many);
    }

    /// Every single-byte change to a merged blob either fails to load or loads into an arena
    /// whose every read stays inside its data: a crafted blob answers wrong, never out of bounds.
    #[test]
    fn a_mutated_merged_arena_never_reads_out_of_bounds() {
        let long = "q".repeat(300);
        let mut keys: Vec<String> = (0..60).map(|i| format!("{i:02}é")).collect();
        keys.push(long);
        keys.sort_unstable();
        let order: Vec<u32> = (0..keys.len() as u32).rev().collect();
        let data_len = keys.iter().map(String::len).sum();
        let fps = vec![0xA5u8; keys.len()];
        for fp in [None, Some(&fps[..])] {
            let good = StringArena::build_cheapest(&keys, &order, data_len, fp, false).to_bytes();
            assert_eq!(good[8] & !(FP | OVERFLOW), MERGED);
            for at in 0..good.len() {
                for xor in [0x01, 0x80, 0xFF] {
                    let mut bad = good.clone();
                    bad[at] ^= xor;
                    if let Ok(arena) = StringArena::from_bytes(&bad) {
                        for i in 0..=arena.len() {
                            let _ = (arena.get(i), arena.get_matching(i, 0xA5));
                            if let Some((lo, hi)) = arena.span(i) {
                                assert!(arena.data_start <= lo && hi <= arena.data_end, "{at}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// `holds` leaves out checks the load has proved, so it has to say what the checked read says:
    /// on every layout, with and without fingerprints, as built and under single-byte changes to a
    /// blob, where a crafted offset answers wrong and never out of bounds.
    #[test]
    fn holds_says_what_the_checked_read_says() {
        let checked = |a: &StringArena, i: usize, key: &str| {
            a.span(i).and_then(|span| a.bytes_at(span)) == Some(key.as_bytes())
        };
        let checked_fp = |a: &StringArena, i: usize, key: &str, fp: u8| {
            a.span_matching(i, fp).and_then(|span| a.bytes_at(span)) == Some(key.as_bytes())
        };
        let agree = |a: &StringArena, keys: &[String], at: &str| {
            let slots = (0..=a.len()).step_by(if cfg!(miri) { 17 } else { 1 });
            let batch: Vec<u64> = slots.clone().chain([a.len()]).map(|i| i as u64).collect();
            let each = |read: &dyn Fn(usize) -> Option<(usize, usize)>| -> Vec<_> {
                batch.iter().map(|&i| read(i as usize)).collect()
            };
            if a.has_fingerprints() {
                for fp in [0xA5, 0x5A] {
                    let want = each(&|i| a.span_matching(i, fp));
                    assert_eq!(
                        a.spans_of(&batch, &vec![fp; batch.len()], 3),
                        want,
                        "{at} fp {fp}"
                    );
                }
            } else {
                assert_eq!(a.spans_of(&batch, &[], 3), each(&|i| a.span(i)), "{at}");
            }
            for i in slots.chain([a.len()]) {
                for key in [keys[i % keys.len()].as_str(), keys[0].as_str(), ""] {
                    let b = key.as_bytes();
                    assert_eq!(a.holds(i, b), checked(a, i, key), "{at} slot {i}");
                    for fp in [0xA5, 0x5A] {
                        let got = a.holds_matching(i, b, fp);
                        assert_eq!(got, checked_fp(a, i, key, fp), "{at} slot {i} fp {fp}");
                    }
                }
            }
        };
        let short: Vec<String> = (0..64).map(|i| format!("k{i}")).collect();
        let long: Vec<String> = (0..200).map(|i| format!("{i:020}")).collect();
        let flat: Vec<String> = long[..40].to_vec();
        let mut escaping = short.clone();
        escaping[30] = "x".repeat(300);
        let mut merging: Vec<String> = (0..60).map(|i| format!("{i:02}é")).collect();
        merging.push("q".repeat(300));
        merging.sort_unstable();
        let order = |keys: &[String]| (0..keys.len() as u32).collect::<Vec<u32>>();
        let total = |keys: &[String]| keys.iter().map(String::len).sum::<usize>();
        // A sample under Miri: every byte and every slot took it past 25 minutes.
        let step = if cfg!(miri) { 97 } else { 1 };
        for fingerprints in [false, true] {
            let fps = [0xA5u8; 200];
            let fp = |keys: &[String]| fingerprints.then(|| fps[..keys.len()].to_vec());
            let plain = |keys: &[String], limit: usize| {
                let fps = fp(keys);
                StringArena::build_exact_limited(
                    keys,
                    keys.len(),
                    total(keys),
                    fps.as_deref(),
                    limit,
                )
            };
            let merged = {
                let fps = fp(&merging);
                StringArena::build_cheapest(
                    &merging,
                    &order(&merging),
                    total(&merging),
                    fps.as_deref(),
                    false,
                )
            };
            let bit = if fingerprints { FP } else { 0 };
            let layouts = [
                (&short, plain(&short, NARROW_LIMIT), BLOCK_U8 | bit),
                (&long, plain(&long, NARROW_LIMIT), BLOCK_U16 | bit),
                (&flat, plain(&flat, NARROW_LIMIT), NARROW as u8 | bit),
                (
                    &escaping,
                    plain(&escaping, NARROW_LIMIT),
                    BLOCK_U8 | OVERFLOW | bit,
                ),
                (&short, plain(&short, 16), BLOCK_U8 | WIDE_BASE | bit),
                (&merging, merged, MERGED | OVERFLOW | bit),
            ];
            for (keys, arena, tag) in layouts {
                assert_eq!(arena.tag(), tag);
                for (i, key) in keys.iter().enumerate() {
                    assert!(arena.holds(i, key.as_bytes()), "tag {tag:#x} slot {i}");
                }
                agree(&arena, keys, "built");
                let good = arena.to_bytes();
                for at in (0..arena.data_start + 8).step_by(step) {
                    for xor in [0x01, 0x80, 0xFF] {
                        let mut bad = good.clone();
                        bad[at] ^= xor;
                        if let Ok(arena) = StringArena::from_bytes(&bad) {
                            agree(&arena, keys, &format!("tag {tag:#x} byte {at} ^ {xor:#x}"));
                        }
                    }
                }
            }
        }
    }

    /// The wide-base bit means nothing on a flat table, and on a blocked one it changes the
    /// block's size — so a tag that claims it over bytes laid out without it is refused, not read
    /// off by one base width.
    #[test]
    fn a_wide_base_bit_is_refused_where_it_does_not_belong() {
        let mut flat = Vec::new();
        flat.extend_from_slice(&3u64.to_le_bytes());
        flat.push(NARROW as u8 | WIDE_BASE);
        for o in [0u32, 5, 11] {
            flat.extend_from_slice(&o.to_le_bytes());
        }
        flat.extend_from_slice(b"applebanana");
        assert!(StringArena::from_bytes(&flat).is_err());
        let mut blocked = StringArena::build(["apple", "banana"]).to_bytes();
        blocked[8] = BLOCK_U8 | WIDE_BASE;
        assert!(StringArena::from_bytes(&blocked).is_err());
    }

    /// A ranked arena answers each slot's rank, blocked with two-byte offsets and merged, with
    /// fingerprints and without, as built and loaded back: `rank_if_holds` for the slot's own key
    /// and not another, `rank_at` without a key, `None` past the slots. These are the layouts the
    /// golden `BMPA` blobs do not hold, kept small, since the weekly Miri job runs `arena::`
    /// big-endian and on 32 bits.
    #[test]
    fn a_ranked_arena_answers_its_ranks_in_every_layout() {
        let long: Vec<String> = (0..200).map(|i| format!("{i:020}")).collect();
        let short: Vec<String> = (0..40).map(|i| format!("k{i:02}")).collect();
        let fps: Vec<u8> = (0..200).map(|i| i as u8 | 1).collect();
        for with_fps in [false, true] {
            let keys: Vec<&str> = long.iter().map(String::as_str).collect();
            let ranks: Vec<u32> = (0..200).rev().collect();
            let fp = with_fps.then_some(&fps[..200]);
            let blocked = StringArena::build_exact_ranked(&keys, fp, &ranks);
            assert_eq!(blocked.tag() & !FP, BLOCK_U16);
            answers_ranks(&blocked, &keys, &ranks, fp);

            let order: Vec<u32> = (0..40).rev().collect();
            let keys: Vec<&str> = order.iter().map(|&k| short[k as usize].as_str()).collect();
            let lens: Vec<u32> = keys.iter().map(|k| k.len() as u32).collect();
            let fp = with_fps.then_some(&fps[..40]);
            let merged =
                StringArena::merged(&short, &order, &lens, fp, None, Some(&order)).unwrap();
            assert_eq!(merged.tag() & !FP, MERGED);
            answers_ranks(&merged, &keys, &order, fp);
        }
    }

    fn answers_ranks(built: &StringArena, keys: &[&str], ranks: &[u32], fps: Option<&[u8]>) {
        let loaded =
            StringArena::from_shared(SharedBytes::copy_of(&built.to_bytes()), true).unwrap();
        for arena in [built, &loaded] {
            for (i, (key, &rank)) in keys.iter().zip(ranks).enumerate() {
                assert_eq!(
                    arena.rank_if_holds(i, key.as_bytes()),
                    Some(rank),
                    "slot {i}"
                );
                assert_eq!(arena.rank_if_holds(i, b"absent"), None, "slot {i}");
                assert_eq!(arena.rank_at(i), Some(rank), "slot {i}");
                let span = arena.span_in::<true>(i).unwrap();
                assert_eq!(arena.str_at(span), Some(*key), "slot {i}");
                if let Some(fps) = fps {
                    let key = key.as_bytes();
                    assert_eq!(arena.rank_if_holds_matching(i, key, fps[i]), Some(rank));
                    assert_eq!(arena.rank_if_holds_matching(i, key, !fps[i]), None);
                }
            }
            assert_eq!(arena.rank_at(keys.len()), None);
        }
    }
}
