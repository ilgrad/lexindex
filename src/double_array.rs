//! A character-wise double-array trie: the dictionary-matching queries — every key that is a
//! prefix of a text, the longest one, every key occurring anywhere in it — at one load a character.
//!
//! A double array numbers a trie's edges so that the child of the node at base `b` along label
//! `x` sits in slot `b + x`, and a walk is one indexed load a step, checked by the label the slot
//! holds. Here a label is a **character**, not a byte: the lexicon's characters are numbered by
//! frequency, 1 for the most frequent, through a table indexed by code point, so a Chinese word of
//! three characters is three steps rather than nine, and the frequent characters crowd the low
//! labels, where the rows pack densely.
//!
//! Each slot is eight bytes and holds everything a step reads — the label, whether a key ends
//! there, whether anything continues, the child's base and the key's id — so a match costs no load
//! past the slot that reaches it. Bases are unique, which makes the label check exact. The ids are
//! the keys' ranks in byte order, the ids [`StringIndex`](crate::StringIndex) and
//! [`DictIndex`](crate::DictIndex) assign to the same keys, so either of them spells an id back.
//!
//! Placement puts the root at base 0 and every other row at the lowest base where all its slots
//! are free, the rows with the most children first — a row of several children no lower than a
//! window under the top once the holes below it are fewer than the single children left to fill
//! them, so that a build stays linear in its keys: on jieba's lexicon three slots in four are used.
//!
//! The blob is the header, the slots, the code table and the characters past the Basic
//! Multilingual Plane. Every load walks the slots once, so that no slot names a base whose row
//! runs past the array or an id past the end: the walks then read without a bounds check, and a
//! crafted blob answers wrong ids, never out-of-range ones.

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::mem::MaybeUninit;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use std::sync::{Mutex, RwLock};

use crate::IndexError;
use crate::blob::SharedBytes;
use crate::pages::Pages;

/// `[magic 4][n u64][empty u64][slots u64][table u32][supp u32][max_label u32][payload u64]
/// [reserved 12, zero][check u32]`, then the slots (8 B each), the code table (2 B each) and the
/// supplementary characters (code point u32, label u32). Sixty-four bytes rather than the 52 the
/// fields need, so that a slot is as aligned as the blob, and a blob here starts at 16 bytes or
/// better — on a page when mapped, on a huge page past 2 MiB: no slot straddles a cache line.
const MAGIC: &[u8; 4] = b"BDA1";
const HEADER: usize = 64;
const RESERVED: usize = 48;
const CHECKED: usize = 60; // header bytes the trailing check covers
const SUPP_ENTRY: usize = 8;

/// A slot: label (16 bits) | a key ends here | nothing continues | base (23) | id (23).
const LABEL_MASK: u64 = 0xFFFF;
const WORD: u64 = 1 << 16;
const LEAF: u64 = 1 << 17;
const BASE_SHIFT: u32 = 18;
const BASE_BITS: u32 = 23;
const BASE_MASK: u64 = (1 << BASE_BITS) - 1;
const ID_SHIFT: u32 = BASE_SHIFT + BASE_BITS;

/// Ids and bases are 23 bits.
pub(crate) const MAX_KEYS: usize = 1 << (64 - ID_SHIFT);
pub(crate) const MAX_SLOTS: usize = 1 << BASE_BITS;
/// Label 0 is "not in the lexicon".
const MAX_ALPHABET: usize = LABEL_MASK as usize;
/// The code table covers the Basic Multilingual Plane; the characters past it are looked up.
const BMP: u32 = 0x1_0000;

/// No key ends at this node.
const NO_WORD: u32 = u32::MAX;

/// Texts up to this many bytes are decoded into buffers on the stack.
const STACK_TEXT: usize = 256;

/// An immutable character-wise double-array trie over a set of strings.
pub struct DoubleArrayIndex {
    /// The whole blob, for [`to_bytes`](Self::to_bytes) and [`save`](Self::save).
    blob: SharedBytes,
    /// Eight bytes a slot.
    slots: SharedBytes,
    /// A label for every code point below the table's length, two bytes each.
    table: SharedBytes,
    /// `(code point, label)` past the Basic Multilingual Plane, ascending.
    supp: Box<[(u32, u16)]>,
    n: usize,
    /// The empty key's id: no slot can hold it, since it ends at the root.
    empty: Option<u64>,
}

/// The code point starting at `b[i]` and its width.
///
/// # Safety
/// `b[i..]` must start with a whole UTF-8 sequence.
#[inline(always)]
unsafe fn decode(b: &[u8], i: usize) -> (u32, usize) {
    // SAFETY: a UTF-8 sequence carries as many continuation bytes as its lead says.
    unsafe {
        let b0 = u32::from(*b.get_unchecked(i));
        if b0 < 0x80 {
            (b0, 1)
        } else if b0 < 0xE0 {
            (
                (b0 & 0x1F) << 6 | u32::from(*b.get_unchecked(i + 1)) & 0x3F,
                2,
            )
        } else if b0 < 0xF0 {
            (
                (b0 & 0x0F) << 12
                    | (u32::from(*b.get_unchecked(i + 1)) & 0x3F) << 6
                    | u32::from(*b.get_unchecked(i + 2)) & 0x3F,
                3,
            )
        } else {
            (
                (b0 & 0x07) << 18
                    | (u32::from(*b.get_unchecked(i + 1)) & 0x3F) << 12
                    | (u32::from(*b.get_unchecked(i + 2)) & 0x3F) << 6
                    | u32::from(*b.get_unchecked(i + 3)) & 0x3F,
                4,
            )
        }
    }
}

/// Slot `s` of the array at `slots`, which holds `len` of them.
///
/// # Safety
/// `s` must be below `len`.
#[inline(always)]
unsafe fn slot(slots: *const u8, len: usize, s: usize) -> u64 {
    // What makes this hold is the walk over every slot at load. The fuzz targets and Miri run with
    // debug assertions, so a blob that walk lets through and a query then reads past shows here.
    debug_assert!(s < len, "slot {s} of {len}");
    // SAFETY: slot `s` is eight bytes inside the array, and a byte array needs no alignment.
    u64::from_le_bytes(unsafe { *slots.add(8 * s).cast::<[u8; 8]>() })
}

/// The slots in use, as bits, sized for the largest array a slot can address, so that no search
/// runs off the end; and a summary bit a word, set while the word has a free slot, so that a search
/// crosses the densely packed bottom of the array 64 words at a time.
#[derive(Clone)]
struct Occupancy {
    used: Vec<u64>,
    open: Vec<u64>,
    /// Bases taken, one bit each, `pad` words up: bases are unique, and a search reads the bits up
    /// to `max_label` below a first child's slot, which near slot 0 lie below base 0, and are clear.
    taken: Vec<u64>,
    pad: usize,
}

impl Occupancy {
    fn new(max_label: usize) -> Self {
        // A search stops at the last base that fits, tests `CHUNK` words from there, and reads
        // the word after each; a row's last child is `max_label` past its base.
        let words = (MAX_SLOTS + max_label) / 64 + CHUNK + 4;
        let pad = max_label / 64 + 1;
        Self {
            used: vec![0; words],
            open: vec![u64::MAX; words / 64 + 2],
            taken: vec![0; words + pad],
            pad,
        }
    }

    fn take(&mut self, s: usize) {
        let w = s / 64;
        self.used[w] |= 1 << (s % 64);
        if self.used[w] == u64::MAX {
            self.open[w / 64] &= !(1 << (w % 64));
        }
    }

    fn take_base(&mut self, b: usize) {
        let x = b + 64 * self.pad;
        self.taken[x / 64] |= 1 << (x % 64);
    }

    /// The first word at or after `w` with a free slot.
    fn open_from(&self, w: usize) -> usize {
        let mut j = w / 64;
        let mut m = self.open[j] & u64::MAX << (w % 64);
        while m == 0 {
            j += 1;
            m = self.open[j];
        }
        j * 64 + m.trailing_zeros() as usize
    }

    /// Bit `j` set while word `w + j` has a free slot, for the `CHUNK` words from `w`.
    fn open_words(&self, w: usize) -> u64 {
        window(&self.open, w / 64, (w % 64) as u32) & (u64::MAX >> (64 - CHUNK))
    }

    /// The bit offset in `taken` of the base whose child `c0` is word `w`'s first slot.
    fn base_at(&self, w: usize, c0: usize) -> (usize, u32) {
        let x = 64 * (w + self.pad) - c0;
        (x / 64, (x % 64) as u32)
    }

    /// Word `w`'s slots a child with label `c0` could take: free, and its base not taken.
    fn candidates(&self, w: usize, c0: usize) -> u64 {
        let (q, s) = self.base_at(w, c0);
        !self.used[w] & !window(&self.taken, q, s)
    }

    /// The same for the `CHUNK` words from `w0`.
    #[inline(always)]
    fn candidates_chunk(&self, w0: usize, c0: usize) -> [u64; CHUNK] {
        let (q, s) = self.base_at(w0, c0);
        let used: &[u64; CHUNK] = self.used[w0..w0 + CHUNK].try_into().expect("CHUNK words");
        let taken: &[u64; CHUNK + 1] = self.taken[q..q + CHUNK + 1]
            .try_into()
            .expect("CHUNK + 1 words");
        let mut fit = [0u64; CHUNK];
        if s == 0 {
            for j in 0..CHUNK {
                fit[j] = !used[j] & !taken[j];
            }
        } else {
            for j in 0..CHUNK {
                fit[j] = !used[j] & !(taken[j] >> s | taken[j + 1] << (64 - s));
            }
        }
        fit
    }
}

/// Words of candidate bases a search tests together: a wide row needs dozens of its children's
/// slots to rule out 64 bases, and the same test over several words at once runs as vector code.
const CHUNK: usize = 32;

/// A chunk with this few words holding a free slot is tested a word at a time: past the densely
/// packed bottom, a two-child row's search crosses chunks with one such word each.
const SPARSE: u32 = 4;

/// Bits `64 q + s .. 64 q + s + 64` of a bitmap, `s < 64`.
#[inline(always)]
fn window(words: &[u64], q: usize, s: u32) -> u64 {
    if s == 0 {
        return words[q];
    }
    words[q] >> s | words[q + 1] << (64 - s)
}

/// The explicit trie placement works from, breadth first from the root at 0: node `v`'s children
/// are the nodes `first[v] .. first[v + 1]`, in label order.
struct Trie {
    label: Vec<u16>,
    word: Vec<u32>,
    first: Vec<u32>,
}

impl Trie {
    /// `keys[id]` as labels are `labels[starts[id] .. starts[id + 1]]`, the keys distinct and in
    /// byte order from `first_key` on, and none of them empty.
    ///
    /// Byte order puts the keys under a node in one run of ids, as label order would, but runs
    /// its children in code-point order: each node's are sorted by label before they are numbered.
    fn build(labels: &[u16], starts: &[usize], first_key: usize) -> Self {
        let n = starts.len() - 1;
        let mut t = Trie {
            label: vec![0],
            word: vec![NO_WORD],
            first: Vec::new(),
        };
        // (lo, hi, depth): the keys under node `off + i` at `span[i]`, a range of ids. The spans
        // of numbered nodes are dropped once they are half the vector, so it holds about the
        // breadth-first frontier rather than a triple a node: as a triple a node it was 96 MB of
        // the 272 MB a build over a million domain names peaked at.
        let mut span: Vec<(u32, u32, u32)> = vec![(first_key as u32, n as u32, 0)];
        let mut off = 0;
        let mut runs: Vec<(u16, u32, u32)> = Vec::new();
        let mut v = 0;
        while v < t.label.len() {
            if 2 * (v - off) > span.len() {
                span.drain(..v - off);
                off = v;
            }
            let (mut lo, hi, d) = span[v - off];
            let d = d as usize;
            // The key the node spells sorts first among the keys under it.
            if lo < hi && starts[lo as usize + 1] - starts[lo as usize] == d {
                t.word[v] = lo;
                lo += 1;
            }
            t.first.push(t.label.len() as u32);
            // Every key left is longer than `d`: it extends the node's, and is not it.
            runs.clear();
            let mut i = lo;
            while i < hi {
                let c = labels[starts[i as usize] + d];
                let mut j = i + 1;
                while j < hi && labels[starts[j as usize] + d] == c {
                    j += 1;
                }
                runs.push((c, i, j));
                i = j;
            }
            runs.sort_unstable_by_key(|r| r.0);
            for &(c, i, j) in &runs {
                t.label.push(c);
                t.word.push(NO_WORD);
                span.push((i, j, d as u32 + 1));
            }
            v += 1;
        }
        t.first.push(t.label.len() as u32);
        t
    }

    fn kids(&self, v: usize) -> std::ops::Range<usize> {
        self.first[v] as usize..self.first[v + 1] as usize
    }
}

/// The slot the lowest search a set of labels could succeed at starts from, for a row's first
/// label, its first two, and all of them.
///
/// A row fits at base `b` when no row has `b` and every slot `b + c` of its labels is free. Slots and
/// bases are only ever taken, so for any set of labels the lowest slot its first child could take
/// never moves down, and a search that started at or below that slot and found it leaves it for
/// the next row with the same labels: the next search skips, exactly, what this one proved has no
/// room. A pair's or a set's floor found inside the [`WINDOW`] is the lowest fit at or above the
/// window's start; that start only rises too, so the floor still bounds every later search inside
/// it, and one outside it at worst skips a hole. On a small alphabet the free slots left low in the array suit no label, and without the
/// floors every row rescanned them: a build over 480 k English words took 16.6 s, and 0.5 with
/// them, placing every row where it did before.
#[derive(Clone)]
struct Floors {
    first: Vec<usize>,
    pair: Vec<usize>,
    all: Vec<usize>,
}

impl Floors {
    fn new(max_label: usize, keys: &Keys) -> Self {
        Self {
            // A first child's slot is at least its label: bases start at 0.
            first: (0..=max_label).collect(),
            pair: vec![0; keys.pairs],
            all: vec![0; keys.sets],
        }
    }

    /// The floors for the first label, the first two and all of them, 0 where none is known.
    fn get(&self, labels: &[u16], key: Key) -> (usize, usize, usize) {
        let at = |v: &[usize], i: u32| v.get(i as usize).copied().unwrap_or(0);
        (
            self.first[usize::from(labels[0])],
            at(&self.pair, key.pair),
            at(&self.all, key.set),
        )
    }

    fn set(v: &mut [usize], i: u32, slot: usize) {
        if let Some(f) = v.get_mut(i as usize) {
            *f = slot;
        }
    }
}

/// Which floors a row shares: rows with the same first two labels share a pair's, rows with the
/// same labels, three or more, a set's. Numbered once before placement, so that no search or
/// commit hashes a row's labels.
#[derive(Clone, Copy)]
struct Key {
    pair: u32,
    set: u32,
}

impl Key {
    /// A row of one child's: no pair, no set.
    const SINGLE: Key = Key {
        pair: u32::MAX,
        set: u32::MAX,
    };
}

/// The [`Key`] of every row of two or more children, in placement order, and how many pairs and
/// sets they number.
struct Keys {
    of: Vec<Key>,
    pairs: usize,
    sets: usize,
}

impl Keys {
    fn new(t: &Trie, rows: &[u32]) -> Self {
        let mut pairs: HashMap<(u16, u16), u32> = HashMap::new();
        let mut sets: HashMap<&[u16], u32> = HashMap::new();
        let of = rows
            .iter()
            .map(|&v| {
                let labels = &t.label[t.kids(v as usize)];
                let n = pairs.len() as u32;
                let pair = *pairs.entry((labels[0], labels[1])).or_insert(n);
                let set = if labels.len() > 2 {
                    let n = sets.len() as u32;
                    *sets.entry(labels).or_insert(n)
                } else {
                    u32::MAX
                };
                Key { pair, set }
            })
            .collect();
        Keys {
            of,
            pairs: pairs.len(),
            sets: sets.len(),
        }
    }
}

/// A row of two or more children searches no lower than this many slots under the highest slot
/// taken, or four times the alphabet if that is wider — while the free slots under the top are
/// fewer than half the single-child rows still to place. Those rows come last and fill holes from
/// the bottom, so a hole a wider row skips is filled anyway, and the array is no larger.
///
/// Without it every such row searched the whole occupied array, whose holes suit single children
/// only: on 2^21 Chinese titles a row scanned 0.5–1 M slots before it fit, 4× as far as at 2^19, and
/// the build was quadratic. With it the build there took 79 % fewer instructions, on English words
/// 11 % fewer, and the array was 0.05–0.25 % smaller on every other corpus measured; a small array
/// over a wide alphabet (the jieba dictionary, 670 k slots, 12 045 labels) has more holes than
/// single children for most of its build and keeps its size, if not every base.
const WINDOW: usize = 1 << 16;

/// Words an exact search crosses before it starts again at the [`WINDOW`]'s start, whatever the
/// holes: a bound on the work a row costs on keys chosen to make every row search the whole array.
const SEARCH_CAP: usize = 1 << 14;

// The rows of two or more children placed and their search rounds, `CHUNK` words each: what the
// test that holds a build's work to its keys reads. A search counts its rounds on its own thread.
#[cfg(test)]
thread_local!(static WORK: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) });

/// The slot of the lowest set bit of `fit`, whose word 0 is word `w0` of the array.
#[inline(always)]
fn lowest(fit: &[u64; CHUNK], w0: usize) -> Option<usize> {
    let j = fit.iter().position(|&f| f != 0)?;
    Some(64 * (w0 + j) + fit[j].trailing_zeros() as usize)
}

/// How a search ended.
#[derive(Clone, Copy)]
enum End {
    /// The lowest first-child slot at or above the start where the row fits.
    Fit(usize),
    /// The search crossed [`SEARCH_CAP`] words below the window's start and was told not to jump.
    Capped,
    /// A round would start past the last word a base can use.
    Full,
}

/// A search's end, and the lowest slots it passed where the first child, and the first two
/// children, could go — the floors it learns — if it was asked for them; and the fits it passed,
/// `fits[..n]`: every one from the start up to `scanned`, at most `N`. The serial search lists one
/// and stops at it; `N` is a constant so that it carries no list.
#[derive(Clone, Copy)]
struct Found<const N: usize> {
    end: End,
    first: Option<usize>,
    pair: Option<usize>,
    fits: [usize; N],
    n: usize,
    scanned: usize,
}

/// The fits a helper's search lists, those in the round of `CHUNK` words where it finds the first:
/// when the lowest is taken by a row committed meanwhile, the next one that still fits is the
/// serial search's, and the committing thread searches only past the round.
const FITS: usize = 8;

/// What a search is held to besides its row and its start.
struct Bounds {
    /// The slot the cap counts from: the serial search's start.
    origin: usize,
    /// The window's start; a row of one child has none.
    reach: usize,
    wide: bool,
    last_word: usize,
    first: bool,
    pair: bool,
    /// At the cap, go on from `reach` as the serial search does, rather than stop.
    jump: bool,
}

impl Occupancy {
    /// The lowest first-child slot at or above `e` where the row whose first label is `c0`, and
    /// whose other children sit `rel` from it, fits: a free slot for every child and a base no row
    /// has. The search walks the free slots its first child could take, `CHUNK` words of 64 at a
    /// time, and tests the bases they imply against the other children's slots, 64 bases a word at
    /// once. It reads the occupancy only, so that searches against one state can run together.
    #[inline(always)]
    fn search<const N: usize>(
        &self,
        c0: usize,
        rel: &[(usize, u32)],
        mut e: usize,
        q: &Bounds,
    ) -> Found<N> {
        let (mut first, mut pair) = (q.first, q.pair);
        let mut found = Found {
            end: End::Full,
            first: None,
            pair: None,
            fits: [0; N],
            n: 0,
            scanned: e,
        };
        found.end = 'search: loop {
            #[cfg(test)]
            if q.wide {
                WORK.with(|w| w.set((w.get().0, w.get().1 + 1)));
            }
            if found.n > 0 {
                found.scanned = e;
                break End::Fit(found.fits[0]);
            }
            if q.wide && e < q.reach && e - q.origin > 64 * SEARCH_CAP {
                if !q.jump {
                    break End::Capped;
                }
                e = q.reach;
                (first, pair) = (false, false);
            }
            let w0 = self.open_from(e / 64);
            if w0 > q.last_word {
                break End::Full;
            }
            let mask0 = if w0 == e / 64 {
                u64::MAX << (e % 64)
            } else {
                u64::MAX
            };
            let open = self.open_words(w0);
            if rel.is_empty() || open.count_ones() <= SPARSE {
                let mut m = open;
                while m != 0 {
                    let j = m.trailing_zeros() as usize;
                    m &= m - 1;
                    let w = w0 + j;
                    let mut f = self.candidates(w, c0);
                    if j == 0 {
                        f &= mask0;
                    }
                    if f == 0 {
                        continue;
                    }
                    if first {
                        found.first = Some(64 * w + f.trailing_zeros() as usize);
                        first = false;
                    }
                    for (r, &(dq, sh)) in rel.iter().enumerate() {
                        f &= !window(&self.used, w + dq, sh);
                        if f == 0 {
                            break;
                        }
                        if r == 0 && pair {
                            found.pair = Some(64 * w + f.trailing_zeros() as usize);
                            pair = false;
                        }
                    }
                    while f != 0 && found.n < N {
                        found.fits[found.n] = 64 * w + f.trailing_zeros() as usize;
                        found.n += 1;
                        f &= f - 1;
                    }
                    if found.n == N {
                        found.scanned = found.fits[found.n - 1] + 1;
                        break 'search End::Fit(found.fits[0]);
                    }
                }
            } else {
                // Bit `i` of `fit[j]` stands for the base whose first child is slot
                // `64 (w0 + j) + i`.
                let mut fit = self.candidates_chunk(w0, c0);
                fit[0] &= mask0;
                if first {
                    if let Some(s) = lowest(&fit, w0) {
                        found.first = Some(s);
                        first = false;
                    }
                }
                for (r, &(dq, sh)) in rel.iter().enumerate() {
                    let from: &[u64; CHUNK + 1] = self.used[w0 + dq..w0 + dq + CHUNK + 1]
                        .try_into()
                        .expect("CHUNK + 1 words");
                    let mut any = 0;
                    if sh == 0 {
                        for j in 0..CHUNK {
                            fit[j] &= !from[j];
                            any |= fit[j];
                        }
                    } else {
                        for j in 0..CHUNK {
                            fit[j] &= !(from[j] >> sh | from[j + 1] << (64 - sh));
                            any |= fit[j];
                        }
                    }
                    if any == 0 {
                        break;
                    }
                    if r == 0 && pair {
                        found.pair = lowest(&fit, w0);
                        pair = false;
                    }
                }
                if lowest(&fit, w0).is_some() {
                    for (j, mut f) in fit.into_iter().enumerate() {
                        while f != 0 && found.n < N {
                            found.fits[found.n] = 64 * (w0 + j) + f.trailing_zeros() as usize;
                            found.n += 1;
                            f &= f - 1;
                        }
                    }
                    if found.n == N {
                        found.scanned = found.fits[found.n - 1] + 1;
                        break 'search End::Fit(found.fits[0]);
                    }
                }
            }
            e = 64 * (w0 + CHUNK);
        };
        found
    }

    /// Whether slot `s` is free and base `s - c0` no row's.
    fn is_candidate(&self, s: usize, c0: usize) -> bool {
        let x = s - c0 + 64 * self.pad;
        self.used[s / 64] >> (s % 64) & 1 == 0 && self.taken[x / 64] >> (x % 64) & 1 == 0
    }

    /// Whether the row of `labels` fits with its first child at slot `s`.
    fn fits(&self, labels: &[u16], s: usize) -> bool {
        let c0 = usize::from(labels[0]);
        self.is_candidate(s, c0)
            && labels[1..].iter().all(|&c| {
                let p = s - c0 + usize::from(c);
                self.used[p / 64] >> (p % 64) & 1 == 0
            })
    }

    /// The lowest slot at or above `e` where a first child `c0` could go — with `pair` the first
    /// of `rel`, the second child, too: the floors a committed row learns, by the same search.
    #[inline(always)]
    fn lowest_candidate(
        &self,
        c0: usize,
        pair: &[(usize, u32)],
        e: usize,
        last_word: usize,
    ) -> Option<usize> {
        let q = Bounds {
            origin: e,
            reach: 0,
            wide: false,
            last_word,
            first: false,
            pair: false,
            jump: true,
        };
        match self.search::<1>(c0, pair, e, &q).end {
            End::Fit(s) => Some(s),
            End::Capped | End::Full => None,
        }
    }
}

/// Where a row's search starts, and which floors it learns.
struct Start {
    e: usize,
    reach: usize,
    wide: bool,
    first: bool,
    pair: bool,
}

/// The other children's slots relative to the first child's, as a word offset and a shift.
fn relative(labels: &[u16], rel: &mut Vec<(usize, u32)>) {
    let c0 = usize::from(labels[0]);
    rel.clear();
    rel.extend(labels[1..].iter().map(|&c| {
        let r = usize::from(c) - c0;
        (r / 64, (r % 64) as u32)
    }));
}

fn too_many() -> IndexError {
    IndexError::Build("double-array: the trie needs more than 8 388 608 slots; bases are 23 bits")
}

/// Rows of two or more children below this many are placed on one thread: under it starting the
/// helpers costs more than the searches they take on.
const PARALLEL_ROWS: usize = 1 << 12;

/// Over a smaller alphabet the rows are placed on one thread too: their searches are short, and
/// checking and committing one costs the committing thread about what searching it does. Over
/// English words, domain names, identifiers and digits (10 to 69 labels) a parallel build was
/// slower at every thread count tried; over Chinese words and titles (12 045 and 13 695) faster.
const PARALLEL_LABELS: usize = 1 << 10;

/// The most threads placement runs on. The committing thread's work grows with the helpers' lead,
/// and the lead with their number: on jieba's lexicon 6 to 8 threads, one a core, built fastest,
/// 16 (two a core) more slowly than 6.
const MAX_THREADS: usize = 8;

/// The threads a parallel placement runs on over `cores` physical cores: one a core, as the chunk
/// test gains nothing from a core's second hardware thread, and one core left to the rest of the
/// system, as the [`Team`]'s threads wait for each other every row and the row for whichever one
/// the OS has put aside — at most [`MAX_THREADS`], and never none.
fn placement_threads(cores: usize) -> usize {
    cores.saturating_sub(1).clamp(1, MAX_THREADS)
}

/// The physical cores among the CPUs this thread may run on, at most `available_parallelism`,
/// which a cgroup's CPU quota caps too; `available_parallelism` itself off Linux, or where the
/// topology cannot be read.
fn physical_cores() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    #[cfg(target_os = "linux")]
    if let Some(cores) = linux_cores() {
        return cores.min(cpus);
    }
    cpus
}

/// The cores of the online CPUs this thread's affinity mask allows, as sysfs groups them: the
/// distinct sets of hardware threads that share one. `None` where a read or a parse fails.
#[cfg(target_os = "linux")]
fn linux_cores() -> Option<usize> {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    // This thread's mask, which the helpers it starts inherit; before Linux 3.17 the process's.
    let status = read("/proc/thread-self/status").or_else(|| read("/proc/self/status"))?;
    let allowed = status
        .lines()
        .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))?;
    // The mask may name CPUs that are offline, or absent: it starts as every CPU the kernel could
    // bring up.
    let mut online = cpu_list(&read("/sys/devices/system/cpu/online")?)?;
    online.sort_unstable();
    let mut cores = Vec::new();
    for cpu in cpu_list(allowed)? {
        if online.binary_search(&cpu).is_err() {
            continue;
        }
        let dir = format!("/sys/devices/system/cpu/cpu{cpu}/topology");
        let siblings = read(&format!("{dir}/core_cpus_list"))
            .or_else(|| read(&format!("{dir}/thread_siblings_list")))?;
        cores.push(cpu_list(&siblings)?);
    }
    cores.sort_unstable();
    cores.dedup();
    (!cores.is_empty()).then_some(cores.len())
}

/// The CPUs a Linux CPU list names, such as `0-3,8,10-11`; `None` for anything else.
#[cfg(target_os = "linux")]
fn cpu_list(s: &str) -> Option<Vec<usize>> {
    let mut cpus = Vec::new();
    for part in s.trim().split(',') {
        let (lo, hi) = part.split_once('-').unwrap_or((part, part));
        let (lo, hi): (usize, usize) = (lo.parse().ok()?, hi.parse().ok()?);
        // Far past any kernel's CPU count: a list no kernel wrote does not allocate at will.
        if lo > hi || hi >= 1 << 16 {
            return None;
        }
        cpus.extend(lo..=hi);
    }
    Some(cpus)
}

/// What no row changes: the window's span, the last word a base can use, the alphabet.
#[derive(Clone, Copy)]
struct Limits {
    span: usize,
    last_word: usize,
    max_label: usize,
}

/// What the rows placed so far took and taught: everything a search reads.
#[derive(Clone)]
struct State {
    o: Occupancy,
    floors: Floors,
    /// Every slot below is in use.
    lo: usize,
    /// The highest slot taken, the slots taken, and the single-child rows still to place.
    top: usize,
    used: usize,
    singles: usize,
}

impl State {
    fn new(t: &Trie, max_label: usize, keys: &Keys, singles: usize) -> Self {
        let mut o = Occupancy::new(max_label);
        o.take(0);
        o.take_base(0);
        for k in t.kids(0) {
            o.take(usize::from(t.label[k]));
        }
        State {
            o,
            floors: Floors::new(max_label, keys),
            lo: 0,
            top: 0,
            used: 1 + t.kids(0).len(),
            singles,
        }
    }

    /// The lowest free slot, at or above `self.lo`.
    fn lowest_free(&self) -> usize {
        let w = self.o.open_from(self.lo / 64);
        64 * w + (!self.o.used[w]).trailing_zeros() as usize
    }

    /// Where the search for the row of `labels` starts with every slot below `lo` in use. Its
    /// first child's slot: every base is at least 0, every slot below `lo` is used, and every
    /// floor holds. A floor is learned only by a search that started at or below it, and a longer
    /// set's floor can lie above a shorter one's.
    fn start(&self, labels: &[u16], key: Key, lo: usize, lim: Limits) -> Start {
        let (f1, f2, fall) = self.floors.get(labels, key);
        let e1 = lo.max(f1);
        let e2 = e1.max(f2);
        let wide = labels.len() > 1;
        let reach = if wide {
            self.top.saturating_sub(lim.span)
        } else {
            0
        };
        let free = (self.top + 1).saturating_sub(self.used);
        let from = if 2 * free < self.singles { reach } else { 0 };
        let e = e2.max(fall).max(from);
        Start {
            e,
            reach,
            wide,
            first: e == e1,
            pair: e == e2.max(from) && wide,
        }
    }

    /// The serial search for the row of `labels`: its first child's slot and the floors it learns.
    #[inline(always)]
    fn search_row(
        &mut self,
        labels: &[u16],
        key: Key,
        rel: &[(usize, u32)],
        lim: Limits,
    ) -> Result<(usize, Option<usize>, Option<usize>), IndexError> {
        self.lo = self.lowest_free();
        let st = self.start(labels, key, self.lo, lim);
        let f = self
            .o
            .search::<1>(usize::from(labels[0]), rel, st.e, &st.bounds(lim, true));
        match f.end {
            End::Fit(s) => Ok((s, f.first, f.pair)),
            End::Full => Err(too_many()),
            End::Capped => unreachable!("a search that jumps at the cap never stops at it"),
        }
    }

    /// The search for the row of `labels` against this state, from where it would start now,
    /// asking for every floor: what a helper runs against a snapshot. Returns the start too.
    #[inline(always)]
    fn speculate(
        &self,
        labels: &[u16],
        key: Key,
        rel: &[(usize, u32)],
        lim: Limits,
    ) -> (usize, Found<FITS>) {
        let st = self.start(labels, key, self.lowest_free(), lim);
        let q = Bounds {
            first: true,
            pair: st.wide,
            ..st.bounds(lim, false)
        };
        (
            st.e,
            self.o.search::<FITS>(usize::from(labels[0]), rel, st.e, &q),
        )
    }

    /// What the serial search for the row of `labels` would find in this state, from what a
    /// search `f` from `es` found in an earlier one — or `None` where that says too little.
    ///
    /// The earlier search found the lowest fit at or above `es` there, and the slots and bases
    /// taken since only remove fits. So if the serial start `e` is at or above `es` and the fit
    /// `s` at or above `e`, the serial search finds no fit below `s` either: `s` if it still fits,
    /// else the lowest fit past it. The floors it learns are the lowest candidates at or above
    /// `e`; the earlier search's are those if they still are candidates. A serial search that
    /// reaches the cap jumps, and so differs: it does not reach it within `SEARCH_CAP` words of `e`;
    /// and one that opens a round past the last word refuses: it does not for a fit at or below it.
    #[inline(always)]
    fn validate(
        &mut self,
        labels: &[u16],
        key: Key,
        rel: &[(usize, u32)],
        lim: Limits,
        es: usize,
        f: Found<FITS>,
    ) -> Option<(usize, Option<usize>, Option<usize>)> {
        self.lo = self.lowest_free();
        let st = self.start(labels, key, self.lo, lim);
        let c0 = usize::from(labels[0]);
        let capless = !st.wide || st.e >= st.reach;
        let near = |s: usize| capless || s - st.e <= 64 * SEARCH_CAP;
        let End::Fit(_) = f.end else {
            return None;
        };
        let listed = &f.fits[..f.n];
        if es > st.e || f.scanned <= st.e {
            return None;
        }
        // Every fit of the earlier state from `es` up to `scanned` is listed, and the fits now
        // are among them: the lowest listed one at or above `e` that still fits is the serial
        // search's, and from `scanned` on it searches.
        let s = match listed
            .iter()
            .find(|&&x| x >= st.e && self.o.fits(labels, x))
        {
            Some(&x) => x,
            None => {
                let q = Bounds {
                    first: false,
                    pair: false,
                    ..st.bounds(lim, false)
                };
                match self.o.search::<1>(c0, rel, f.scanned, &q).end {
                    End::Fit(s) => s,
                    End::Capped | End::Full => return None,
                }
            }
        };
        // A fit past the last word can lie in a round the serial search opens past it, and so
        // refuses; the round that holds a fit at or below it opens at or below the fit's word.
        if s / 64 > lim.last_word || !near(s) {
            return None;
        }
        // The earlier search's lowest candidate `x` at or above `es`: none lies below it now
        // either, so the lowest one at or above `e` is `x` if it still is one, else past it.
        let floor = |x: Option<usize>, pair: &[(usize, u32)]| -> Option<usize> {
            let from = match x {
                Some(x) if x >= st.e => x,
                _ => st.e,
            };
            self.o.lowest_candidate(c0, pair, from, lim.last_word)
        };
        let first = if st.first {
            Some(floor(f.first, &[])?)
        } else {
            None
        };
        let pair = if st.pair {
            Some(floor(f.pair, &rel[..1])?)
        } else {
            None
        };
        Some((s, first, pair))
    }

    /// Give the row of `labels` the base whose first child is slot `s`, and keep the floors its
    /// search learned. Returns the base.
    #[inline(always)]
    fn commit(
        &mut self,
        labels: &[u16],
        key: Key,
        s: usize,
        first: Option<usize>,
        pair: Option<usize>,
        max_label: usize,
    ) -> Result<usize, IndexError> {
        let c0 = usize::from(labels[0]);
        if let Some(f) = first {
            self.floors.first[c0] = f;
        }
        if let Some(f) = pair {
            Floors::set(&mut self.floors.pair, key.pair, f);
        }
        Floors::set(&mut self.floors.all, key.set, s);
        // No fit lies below the search's start, which is at least `c0`.
        let b = s - c0;
        if b + max_label >= MAX_SLOTS {
            return Err(too_many());
        }
        self.o.take_base(b);
        for &c in labels {
            self.o.take(b + usize::from(c));
        }
        self.top = self.top.max(b + usize::from(labels[labels.len() - 1]));
        self.used += labels.len();
        self.singles -= usize::from(labels.len() == 1);
        Ok(b)
    }
}

impl Start {
    fn bounds(&self, lim: Limits, jump: bool) -> Bounds {
        Bounds {
            origin: self.e,
            reach: self.reach,
            wide: self.wide,
            last_word: lim.last_word,
            first: self.first,
            pair: self.pair,
            jump,
        }
    }
}

/// The state placement works on, and the bases it has given.
struct Placer<'t> {
    t: &'t Trie,
    lim: Limits,
    s: State,
    base: Vec<u32>,
}

impl Placer<'_> {
    /// Place row `v` by itself.
    #[inline(always)]
    fn place_one(
        &mut self,
        v: usize,
        key: Key,
        rel: &mut Vec<(usize, u32)>,
    ) -> Result<(), IndexError> {
        let t = self.t;
        let labels = &t.label[t.kids(v)];
        relative(labels, rel);
        #[cfg(test)]
        if labels.len() > 1 {
            WORK.with(|w| w.set((w.get().0 + 1, w.get().1)));
        }
        let (s, first, pair) = self.s.search_row(labels, key, rel, self.lim)?;
        self.base[v] = self
            .s
            .commit(labels, key, s, first, pair, self.lim.max_label)? as u32;
        Ok(())
    }
}

/// Every row's base: the root's is 0, and every other row takes the lowest base no row has
/// whose slots are all free — at or above the [`WINDOW`]'s start while it applies — the rows with
/// the most children first. Wide rows are the hard ones to fit, so they go while the array is
/// sparse; the single-child rows, most of a lexicon's, then fill the holes from the bottom.
///
/// A search starts at the highest of its [`Floors`]. With more than one thread, helpers search the
/// rows of two or more children ahead against snapshots of the state, and the calling thread
/// commits every row in order as the serial loop places it ([`State::validate`], [`Pipeline`]):
/// the bases are the same for any thread count, byte for byte.
fn place(t: &Trie, max_label: usize, threads: Option<usize>) -> Result<Vec<u32>, IndexError> {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2.
        return unsafe { place_avx2(t, max_label, threads) };
    }
    place_with(t, max_label, threads, false, TEAM)
}

/// [`place`], its chunk tests four words an instruction rather than two.
///
/// # Safety
/// The CPU must have AVX2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn place_avx2(
    t: &Trie,
    max_label: usize,
    threads: Option<usize>,
) -> Result<Vec<u32>, IndexError> {
    place_with(t, max_label, threads, true, TEAM)
}

/// Inlined into each entry point, so that each compiles it for its own instruction set. `avx2`
/// picks the build every thread a parallel placement starts enters — the AVX2 one only where the
/// CPU has it — and `team` the [`Team`] over the [`Pipeline`]: the tests run each of the four.
/// `threads` is how many threads a parallel placement runs on, `None` for the
/// [`placement_threads`] of the [`physical_cores`], read only once the trie is wide enough.
#[inline(always)]
fn place_with(
    t: &Trie,
    max_label: usize,
    threads: Option<usize>,
    avx2: bool,
    team: bool,
) -> Result<Vec<u32>, IndexError> {
    let mut rows: Vec<u32> = (1..t.label.len() as u32)
        .filter(|&v| !t.kids(v as usize).is_empty())
        .collect();
    rows.sort_by_key(|&v| std::cmp::Reverse(t.kids(v as usize).len()));
    let wide = rows.partition_point(|&v| t.kids(v as usize).len() > 1);
    let lim = Limits {
        span: WINDOW.max(4 * max_label),
        last_word: (MAX_SLOTS - max_label) / 64,
        max_label,
    };
    let keys = Keys::new(t, &rows[..wide]);
    let mut p = Placer {
        t,
        lim,
        s: State::new(t, max_label, &keys, rows.len() - wide),
        base: vec![0; t.label.len()],
    };
    let mut rel = Vec::new();
    let narrow = wide < PARALLEL_ROWS || max_label < PARALLEL_LABELS;
    #[cfg(test)]
    let narrow = narrow && !fault().any_width;
    let threads = match threads {
        _ if narrow => 1,
        Some(threads) => threads.min(MAX_THREADS),
        None => placement_threads(physical_cores()),
    };
    if team && threads > 1 {
        // The team searches the rows of `TEAM_MIN` children or more; the narrower ones are a round
        // or two each, shorter than waking it. Should it disband, the serial loop places the rest.
        let team = rows.partition_point(|&v| t.kids(v as usize).len() >= TEAM_MIN);
        let placed = Team::run(&mut p, &rows[..team], &keys.of[..team], threads, avx2)?;
        for (&v, &key) in rows[placed..wide].iter().zip(&keys.of[placed..]) {
            p.place_one(v as usize, key, &mut rel)?;
        }
    } else if threads > 1 {
        Pipeline::run(&mut p, &rows[..wide], &keys.of, threads, avx2)?;
    } else {
        for (&v, &key) in rows[..wide].iter().zip(&keys.of) {
            p.place_one(v as usize, key, &mut rel)?;
        }
    }
    // The single-child rows all want the lowest hole: searched ahead they would collide.
    for &v in &rows[wide..] {
        p.place_one(v as usize, Key::SINGLE, &mut rel)?;
    }
    Ok(p.base)
}

/// A helper's search for one row, against the snapshot of some number of rows committed.
#[derive(Clone, Copy)]
struct Spec {
    es: usize,
    found: Found<FITS>,
}

/// Helpers search rows ahead of the commit against one of two snapshots of the state, each the
/// state after some number of rows committed; the calling thread commits every row in order, by
/// [`State::validate`] where a helper's search says enough and by its own serial search where it
/// does not or none has finished, and now and then brings the snapshot no helper reads up to date
/// by replaying the rows committed since. Nothing it commits depends on what the helpers did or
/// when, and it never waits on them for long.
struct Pipeline<'a> {
    t: &'a Trie,
    rows: &'a [u32],
    keys: &'a [Key],
    lim: Limits,
    /// Helpers read `snaps[current]`.
    snaps: [RwLock<State>; 2],
    current: AtomicUsize,
    /// The next row to search, and the row past the last one a helper may take.
    next: AtomicUsize,
    limit: AtomicUsize,
    stop: AtomicBool,
    found: Vec<Mutex<Option<Spec>>>,
}

/// Helpers search at most this many rows a thread ahead of the commit.
const AHEAD: usize = 2;

/// How long the committing thread waits for a helper's search before it runs its own: longer than
/// a wide row's search takes, shorter than a helper the scheduler has put aside stays away.
const PATIENCE: std::time::Duration = std::time::Duration::from_micros(500);

impl<'a> Pipeline<'a> {
    /// Place `rows`, of two or more children each, with `threads` threads, the calling one too,
    /// each in the AVX2 build if `avx2` and the CPU has it.
    #[inline(always)]
    fn run(
        p: &mut Placer<'a>,
        rows: &'a [u32],
        keys: &'a [Key],
        threads: usize,
        avx2: bool,
    ) -> Result<(), IndexError> {
        let snap = || RwLock::new(p.s.clone());
        let pl = Pipeline {
            t: p.t,
            rows,
            keys,
            lim: p.lim,
            snaps: [snap(), snap()],
            current: AtomicUsize::new(0),
            next: AtomicUsize::new(0),
            limit: AtomicUsize::new(AHEAD * threads),
            stop: AtomicBool::new(false),
            found: rows.iter().map(|_| Mutex::new(None)).collect(),
        };
        // A closure is compiled for the baseline even inside an AVX2 function: each thread enters
        // the build the caller picked, AVX2 only where the CPU has it.
        #[cfg(target_arch = "x86_64")]
        let avx2 = avx2 && std::is_x86_feature_detected!("avx2");
        #[cfg(not(target_arch = "x86_64"))]
        let _ = avx2;
        std::thread::scope(|scope| {
            // Before the first spawn: `Scope::spawn` panics when the OS refuses a thread, and the
            // helpers already started must stop for the scope to end.
            let _stop = Stop(&pl.stop);
            #[cfg_attr(
                not(test),
                expect(unused_variables, reason = "only a test's fault reads it")
            )]
            for i in 1..threads {
                #[cfg(test)]
                assert_ne!(fault().refuse, i, "the OS refused helper {i}");
                scope.spawn(|| {
                    #[cfg(target_arch = "x86_64")]
                    if avx2 {
                        // SAFETY: the CPU has AVX2.
                        return unsafe { pl.help_avx2() };
                    }
                    pl.help();
                });
            }
            #[cfg(target_arch = "x86_64")]
            if avx2 {
                // SAFETY: the CPU has AVX2.
                return unsafe { pl.commit_all_avx2(p, threads) };
            }
            pl.commit_all(p, threads)
        })
    }

    /// [`Self::help`] with AVX2.
    ///
    /// # Safety
    /// The CPU must have AVX2.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn help_avx2(&self) {
        self.help();
    }

    /// [`Self::commit_all`] with AVX2.
    ///
    /// # Safety
    /// The CPU must have AVX2.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn commit_all_avx2(&self, p: &mut Placer<'_>, threads: usize) -> Result<(), IndexError> {
        self.commit_all(p, threads)
    }

    fn labels(&self, i: usize) -> &'a [u16] {
        &self.t.label[self.t.kids(self.rows[i] as usize)]
    }

    /// A helper: search the next row nobody has taken, until there are none.
    #[inline(always)]
    fn help(&self) {
        let mut rel = Vec::new();
        let mut idle = 0u32;
        while !self.stop.load(Acquire) {
            let i = self.next.load(Relaxed);
            if i >= self.rows.len() {
                return;
            }
            if i >= self.limit.load(Acquire) {
                idle += 1;
                if idle < 1 << 10 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
                continue;
            }
            if self
                .next
                .compare_exchange_weak(i, i + 1, Relaxed, Relaxed)
                .is_err()
            {
                continue;
            }
            idle = 0;
            let labels = self.labels(i);
            relative(labels, &mut rel);
            let spec = {
                let snap = self.snaps[self.current.load(Acquire)]
                    .read()
                    .expect("a double-array placer panicked");
                let (es, found) = snap.speculate(labels, self.keys[i], &rel, self.lim);
                Spec { es, found }
            };
            *self.found[i]
                .lock()
                .expect("a double-array placer panicked") = Some(spec);
        }
    }

    /// The committing thread: every row in order.
    #[inline(always)]
    fn commit_all(&self, p: &mut Placer<'_>, threads: usize) -> Result<(), IndexError> {
        let mut rel = Vec::new();
        // `(row, slot, floors)` of every row committed, to replay into the snapshots, and how
        // many of them each snapshot holds. Only this thread writes a snapshot or `current`.
        let mut log: Vec<(usize, usize, Option<usize>, Option<usize>)> =
            Vec::with_capacity(self.rows.len());
        let mut held = [0usize; 2];
        for j in 0..self.rows.len() {
            self.limit.store(j + AHEAD * threads, Release);
            let c = self.current.load(Relaxed);
            if log.len() - held[c] >= threads {
                if let Ok(mut other) = self.snaps[1 - c].try_write() {
                    for &(i, at, first, pair) in &log[held[1 - c]..] {
                        let key = self.keys[i];
                        other.commit(self.labels(i), key, at, first, pair, self.lim.max_label)?;
                    }
                    other.lo = p.s.lo;
                    held[1 - c] = log.len();
                    drop(other);
                    self.current.store(1 - c, Release);
                }
            }
            let labels = self.labels(j);
            let key = self.keys[j];
            relative(labels, &mut rel);
            let known = self
                .wait(j)
                .and_then(|h| p.s.validate(labels, key, &rel, p.lim, h.es, h.found));
            let (s, first, pair) = match known {
                Some(k) => k,
                None => p.s.search_row(labels, key, &rel, p.lim)?,
            };
            let v = self.rows[j] as usize;
            p.base[v] = p.s.commit(labels, key, s, first, pair, p.lim.max_label)? as u32;
            log.push((j, s, first, pair));
        }
        Ok(())
    }

    /// A helper's search for row `j`, waiting a while for one that is running; `None` if nobody
    /// had taken the row (now this thread has) or the wait ran out.
    fn wait(&self, j: usize) -> Option<Spec> {
        let mut since: Option<std::time::Instant> = None;
        let mut spin = 0u32;
        loop {
            spin = spin.wrapping_add(1);
            if let Some(s) = self.found[j]
                .lock()
                .expect("a double-array placer panicked")
                .take()
            {
                return Some(s);
            }
            if self.next.load(Relaxed) == j
                && self
                    .next
                    .compare_exchange(j, j + 1, Relaxed, Relaxed)
                    .is_ok()
            {
                return None;
            }
            if spin % 64 == 0 {
                let t = *since.get_or_insert_with(std::time::Instant::now);
                if t.elapsed() > PATIENCE {
                    return None;
                }
            }
            std::hint::spin_loop();
        }
    }
}

/// Tells the helpers to stop when the committing thread leaves, by an error or a panic too, so
/// that the scope they run in can end.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Release);
    }
}

/// A fault a test injects into the parallel placements the thread that sets it runs: helper
/// `refuse` (1 and up) does not start, as `Scope::spawn` panics when the OS refuses a thread, team
/// helper `panic` panics inside its first open job, and team helper `stall` sleeps inside every
/// job, as one the OS puts aside there does — the calling thread closes no job before that helper
/// has joined it, so its stalls do not depend on when the OS runs it. 0 for none. And the calling
/// thread waits for every team helper to park before each of the team's first `pause` rows; a
/// `patient` team never disbands. With `any_width` a trie of any width and alphabet is placed in
/// parallel, so that one small enough for Miri is.
#[cfg(test)]
#[derive(Clone, Copy)]
struct Fault {
    refuse: usize,
    panic: usize,
    stall: usize,
    pause: usize,
    patient: bool,
    any_width: bool,
}

#[cfg(test)]
impl Fault {
    const NONE: Fault = Fault {
        refuse: 0,
        panic: 0,
        stall: 0,
        pause: 0,
        patient: false,
        any_width: false,
    };
}

#[cfg(test)]
thread_local!(static FAULT: std::cell::Cell<Fault> = const { std::cell::Cell::new(Fault::NONE) });

// The jobs whose opening woke parked helpers, and the teams disbanded, on this thread: what the
// tests of parking and of a stalled helper read.
#[cfg(test)]
thread_local!(static TEAMS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) });

#[cfg(test)]
fn fault() -> Fault {
    FAULT.with(std::cell::Cell::get)
}

/// Place the rows that the [`Team`] searches with it, rather than with the [`Pipeline`].
const TEAM: bool = true;

/// Rows of at least this many children are searched by the [`Team`].
const TEAM_MIN: usize = 3;

/// A [`Team`] helper with no job spins this many times for one, about 18 µs here — the calling
/// thread opens a job every few microseconds while the team places — then yields [`YIELDS`] times,
/// then parks: the calling thread is placing on its own, or the OS has put it aside.
const SPIN: u32 = 1 << 10;
const YIELDS: u32 = 1 << 6;

/// A parked helper looks for a job, or the end of the team, at least this often.
const PARK: std::time::Duration = std::time::Duration::from_millis(1);

/// The calling thread spins this many times for the helpers to leave a job, about 18 µs here,
/// before it yields to them and times the wait: no clock is read while the team keeps up.
const WAIT_SPIN: u32 = 1 << 10;

/// A wait for the helpers to leave a job longer than this is a stall: a helper the OS put aside
/// inside a block holds the row up until it runs again, a time slice of milliseconds. A wait the
/// team keeps up with is one block's search, microseconds.
const STALL: std::time::Duration = std::time::Duration::from_micros(200);

/// After this many stalls the [`Team`] disbands, and the serial search places the rest of its
/// rows: its threads are waiting on each other more than they search.
const STALLS: usize = 4;

/// The row the [`Team`] searches, and where: the serial search's start and the floors it learns.
struct Job<'a> {
    labels: &'a [u16],
    rel: Vec<(usize, u32)>,
    e: usize,
    first: bool,
    pair: bool,
}

/// What one thread's blocks held: the lowest fit, first-child candidate and pair survivor, each
/// `usize::MAX` for none. A cache line each, so that the threads do not write one line.
#[repr(align(64))]
struct Finds {
    fit: AtomicUsize,
    first: AtomicUsize,
    pair: AtomicUsize,
}

/// Up to [`MAX_THREADS`] threads search one row together, against the one state: the base range
/// from the serial search's start is cut into blocks of `CHUNK` words, block `m` from word
/// `e / 64 + CHUNK m`, which the threads claim in order. Each block's search is the serial one
/// from the block's first slot, and so finds the lowest fit at or above it (it may run past the
/// block's end, never past a fit); the lowest of all the fits found is the serial search's, once
/// every block below the lowest block that found one is searched — and a thread stops claiming
/// only past that block. The floors are the lowest of the blocks' too. A fit past the last word a
/// base can use, or none, is left to the serial search. So the bases are the serial ones for any
/// thread count and any schedule, and nothing is copied or validated.
///
/// The calling thread writes the state and the job only while no helper reads them: it opens a
/// job by `epoch`, closes it by `closed`, and waits for `active` to fall to 0. A helper counts
/// itself in `active` before it checks that the job it saw is still open; with both sides
/// `SeqCst`, either the helper sees it closed or the calling thread sees the helper.
///
/// A helper with no job for long parks, counted in `sleeping`, and the calling thread unparks the
/// helpers as it opens a job while any is counted. A wake it misses costs that helper's share of
/// the job and nothing else: the calling thread searches every block no helper claims, and never
/// waits for a helper that is not in `active`. The team disbands once its waits for a helper the OS
/// put aside have stalled [`STALLS`] times; the serial search, which the team only ever repeats,
/// places the rest.
struct Team<'a> {
    s: UnsafeCell<&'a mut State>,
    job: UnsafeCell<Job<'a>>,
    lim: Limits,
    epoch: AtomicUsize,
    closed: AtomicUsize,
    active: AtomicUsize,
    sleeping: AtomicUsize,
    /// The next block to claim, and the lowest block a fit was found in.
    next: AtomicUsize,
    best: AtomicUsize,
    quit: AtomicBool,
    finds: Vec<Finds>,
    /// The helpers a test has panic inside its first open job, and sleep inside every job, 0 for
    /// none; the last job the sleeping one joined; the rows before which the calling thread waits
    /// for every helper to park.
    #[cfg(test)]
    panics: usize,
    #[cfg(test)]
    stalls: usize,
    #[cfg(test)]
    joined: AtomicUsize,
    #[cfg(test)]
    pauses: usize,
}

/// Tells the team's helpers to quit, and wakes the parked ones, when the calling thread leaves —
/// by an error or a panic too — so that the scope they run in can end.
struct Quit<'a> {
    quit: &'a AtomicBool,
    helpers: Vec<std::thread::Thread>,
}

impl Drop for Quit<'_> {
    fn drop(&mut self) {
        self.quit.store(true, Release);
        for h in &self.helpers {
            h.unpark();
        }
    }
}

/// A helper's count in [`Team`]'s `active`, given back when it leaves the job — by a panic too,
/// or the calling thread waits for it for ever.
struct Active<'a>(&'a AtomicUsize);

impl<'a> Active<'a> {
    fn enter(active: &'a AtomicUsize) -> Self {
        active.fetch_add(1, SeqCst);
        Active(active)
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Release);
    }
}

// SAFETY: `s` and `job` are only written by the calling thread while no helper is in `active` for
// an open job (`Team::search`), and only read by helpers that are; see the type's comment.
unsafe impl Sync for Team<'_> {}

impl<'a> Team<'a> {
    /// Place `rows` in order, the team searching each, with `threads` threads, the calling one too,
    /// each in the AVX2 build if `avx2` and the CPU has it. Returns how many it placed: all of
    /// them, or the rows before the team disbanded.
    #[inline(always)]
    fn run(
        p: &mut Placer<'a>,
        rows: &[u32],
        keys: &[Key],
        threads: usize,
        avx2: bool,
    ) -> Result<usize, IndexError> {
        let t = p.t;
        let team = Team {
            s: UnsafeCell::new(&mut p.s),
            job: UnsafeCell::new(Job {
                labels: &[],
                rel: Vec::new(),
                e: 0,
                first: false,
                pair: false,
            }),
            lim: p.lim,
            epoch: AtomicUsize::new(0),
            closed: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            sleeping: AtomicUsize::new(0),
            next: AtomicUsize::new(0),
            best: AtomicUsize::new(usize::MAX),
            quit: AtomicBool::new(false),
            finds: (0..threads)
                .map(|_| Finds {
                    fit: AtomicUsize::new(usize::MAX),
                    first: AtomicUsize::new(usize::MAX),
                    pair: AtomicUsize::new(usize::MAX),
                })
                .collect(),
            #[cfg(test)]
            panics: fault().panic,
            #[cfg(test)]
            stalls: fault().stall,
            #[cfg(test)]
            joined: AtomicUsize::new(0),
            #[cfg(test)]
            pauses: fault().pause,
        };
        let base = &mut p.base;
        // As in `Pipeline::run`: each thread enters the caller's build, AVX2 only where it can.
        #[cfg(target_arch = "x86_64")]
        let avx2 = avx2 && std::is_x86_feature_detected!("avx2");
        #[cfg(not(target_arch = "x86_64"))]
        let _ = avx2;
        std::thread::scope(|scope| {
            let mut quit = Quit {
                quit: &team.quit,
                helpers: Vec::new(),
            };
            for slot in 1..threads {
                #[cfg(test)]
                assert_ne!(fault().refuse, slot, "the OS refused helper {slot}");
                let team = &team;
                let helper = scope.spawn(move || {
                    #[cfg(target_arch = "x86_64")]
                    if avx2 {
                        // SAFETY: the CPU has AVX2.
                        return unsafe { team.help_avx2(slot) };
                    }
                    team.help(slot);
                });
                quit.helpers.push(helper.thread().clone());
            }
            #[cfg(target_arch = "x86_64")]
            if avx2 {
                // SAFETY: the CPU has AVX2.
                return unsafe { team.place_all_avx2(t, rows, keys, base, &quit.helpers) };
            }
            team.place_all(t, rows, keys, base, &quit.helpers)
        })
    }

    /// [`Self::help`] with AVX2.
    ///
    /// # Safety
    /// The CPU must have AVX2.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn help_avx2(&self, slot: usize) {
        self.help(slot);
    }

    /// [`Self::place_all`] with AVX2.
    ///
    /// # Safety
    /// The CPU must have AVX2.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn place_all_avx2(
        &self,
        t: &'a Trie,
        rows: &[u32],
        keys: &[Key],
        base: &mut [u32],
        helpers: &[std::thread::Thread],
    ) -> Result<usize, IndexError> {
        self.place_all(t, rows, keys, base, helpers)
    }

    /// A helper: search every job opened, until told to quit.
    #[inline(always)]
    fn help(&self, slot: usize) {
        let mut seen = 0;
        let mut idle = 0u32;
        while !self.quit.load(Acquire) {
            let e = self.epoch.load(Acquire);
            if e == seen {
                idle = idle.saturating_add(1);
                if idle < SPIN {
                    std::hint::spin_loop();
                } else if idle < SPIN + YIELDS {
                    std::thread::yield_now();
                } else {
                    // Counted before it reads `epoch` again, while the calling thread opens a job
                    // before it reads `sleeping`, all four `SeqCst`: this thread sees the job, or
                    // the calling thread sees this one counted and unparks it — before it parks
                    // too, and then the park returns at once.
                    self.sleeping.fetch_add(1, SeqCst);
                    if self.epoch.load(SeqCst) == seen && !self.quit.load(Acquire) {
                        std::thread::park_timeout(PARK);
                    }
                    self.sleeping.fetch_sub(1, Relaxed);
                }
                continue;
            }
            seen = e;
            idle = 0;
            let _active = Active::enter(&self.active);
            if self.closed.load(SeqCst) < seen {
                #[cfg(test)]
                assert_ne!(self.panics, slot, "helper {slot} failed inside a job");
                #[cfg(test)]
                if self.stalls == slot {
                    self.joined.store(seen, SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                self.work(slot);
            }
        }
    }

    /// Search blocks of the open job until none is left below the lowest fit found.
    #[inline(always)]
    fn work(&self, slot: usize) {
        // SAFETY: the job is open and this thread counts in `active`, or is the calling thread
        // between opening and closing it: nothing writes the state or the job.
        let (s, job) = unsafe { (&**self.s.get(), &*self.job.get()) };
        let c0 = usize::from(job.labels[0]);
        let w_e = job.e / 64;
        let (mut fit, mut first, mut pair) = (usize::MAX, usize::MAX, usize::MAX);
        loop {
            let m = self.next.fetch_add(1, Relaxed);
            if m > self.best.load(Relaxed) {
                break;
            }
            let w = w_e + CHUNK * m;
            if w > self.lim.last_word {
                break;
            }
            let e = if m == 0 { job.e } else { 64 * w };
            let q = Bounds {
                origin: e,
                reach: 0,
                wide: false,
                last_word: (w + CHUNK - 1).min(self.lim.last_word),
                first: job.first && first == usize::MAX,
                pair: job.pair && pair == usize::MAX,
                jump: true,
            };
            let f = s.o.search::<1>(c0, &job.rel, e, &q);
            if let Some(x) = f.first {
                first = first.min(x);
            }
            if let Some(x) = f.pair {
                pair = pair.min(x);
            }
            if let End::Fit(x) = f.end {
                fit = fit.min(x);
                self.best.fetch_min(m, Relaxed);
            }
        }
        let out = &self.finds[slot];
        out.fit.store(fit, Relaxed);
        out.first.store(first, Relaxed);
        out.pair.store(pair, Relaxed);
    }

    /// The calling thread: every row in order, the team searching those it may, until the team
    /// has stalled [`STALLS`] times. Returns how many rows it placed.
    #[inline(always)]
    fn place_all(
        &self,
        t: &'a Trie,
        rows: &[u32],
        keys: &[Key],
        base: &mut [u32],
        helpers: &[std::thread::Thread],
    ) -> Result<usize, IndexError> {
        let lim = self.lim;
        let mut stalls = 0;
        #[cfg(not(test))]
        let most = STALLS;
        #[cfg(test)]
        let most = if fault().patient { usize::MAX } else { STALLS };
        for (i, (&v, &key)) in rows.iter().zip(keys).enumerate() {
            if stalls >= most {
                #[cfg(test)]
                TEAMS.with(|c| c.set((c.get().0, c.get().1 + 1)));
                return Ok(i);
            }
            #[cfg(test)]
            if i < self.pauses {
                while self.sleeping.load(SeqCst) + 1 < self.finds.len() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            let labels = &t.label[t.kids(v as usize)];
            let (at, first, pair) = self.search(labels, key, lim, helpers, &mut stalls)?;
            // SAFETY: no job is open and no helper is in `active`: this thread alone has the state.
            let s = unsafe { &mut **self.s.get() };
            base[v as usize] = s.commit(labels, key, at, first, pair, lim.max_label)? as u32;
        }
        Ok(rows.len())
    }

    /// Wait for every helper to leave the job just closed; whether the wait stalled.
    fn wait(&self) -> bool {
        let mut spins = 0;
        let mut since = None;
        while self.active.load(SeqCst) != 0 {
            if spins < WAIT_SPIN {
                spins += 1;
                std::hint::spin_loop();
            } else {
                since.get_or_insert_with(std::time::Instant::now);
                // A helper the OS put aside on this thread's CPU may run.
                std::thread::yield_now();
            }
        }
        since.is_some_and(|t| t.elapsed() > STALL)
    }

    /// The serial search's answer for the row of `labels`, by the team where the search cannot
    /// reach the cap (whose jump the blocks do not model), by this thread alone elsewhere; a wait
    /// for the team that stalls counts in `stalls`.
    #[inline(always)]
    fn search(
        &self,
        labels: &'a [u16],
        key: Key,
        lim: Limits,
        helpers: &[std::thread::Thread],
        stalls: &mut usize,
    ) -> Result<(usize, Option<usize>, Option<usize>), IndexError> {
        // SAFETY: no job is open and no helper is in `active`.
        let (s, job) = unsafe { (&mut **self.s.get(), &mut *self.job.get()) };
        relative(labels, &mut job.rel);
        s.lo = s.lowest_free();
        let st = s.start(labels, key, s.lo, lim);
        if st.reach > st.e + 64 * SEARCH_CAP {
            return s.search_row(labels, key, &job.rel, lim);
        }
        job.labels = labels;
        job.e = st.e;
        job.first = st.first;
        job.pair = st.pair;
        self.next.store(0, Relaxed);
        self.best.store(usize::MAX, Relaxed);
        for f in &self.finds {
            f.fit.store(usize::MAX, Relaxed);
            f.first.store(usize::MAX, Relaxed);
            f.pair.store(usize::MAX, Relaxed);
        }
        let epoch = self.epoch.fetch_add(1, SeqCst) + 1;
        if self.sleeping.load(SeqCst) != 0 {
            for h in helpers {
                h.unpark();
            }
            #[cfg(test)]
            TEAMS.with(|c| c.set((c.get().0 + 1, c.get().1)));
        }
        self.work(0);
        #[cfg(test)]
        while self.stalls != 0 && self.joined.load(SeqCst) < epoch {
            std::thread::yield_now();
        }
        self.closed.store(epoch, SeqCst);
        *stalls += usize::from(self.wait());
        let low = |pick: fn(&Finds) -> &AtomicUsize| {
            self.finds
                .iter()
                .map(|f| pick(f).load(Relaxed))
                .min()
                .unwrap_or(usize::MAX)
        };
        let (fit, first, pair) = (low(|f| &f.fit), low(|f| &f.first), low(|f| &f.pair));
        // SAFETY: the job is closed and no helper is in `active`.
        let (s, job) = unsafe { (&mut **self.s.get(), &*self.job.get()) };
        if fit == usize::MAX || fit / 64 > lim.last_word {
            // No fit, or one past the last word a base can use: whether the serial search refuses
            // depends on where its rounds open, so it answers itself.
            return s.search_row(labels, key, &job.rel, lim);
        }
        let some = |x: usize| (x != usize::MAX).then_some(x);
        Ok((fit, some(first), some(pair)))
    }
}

/// Whether some slot names a row running past an array of `n_slots` or an id past `n`, which a
/// walk would follow out of range, or is one no build writes: an empty slot with bits set, an id
/// where no key ends, a leaf with a base or without a key.
///
/// No branch a slot — which slots are empty follows no pattern a predictor learns: flags become
/// masks, each field is held to one bound the flags pick, and a field past its bound is a
/// subtraction whose top bit is set. The loop runs on the slot's two 32-bit halves, four or eight
/// slots an instruction; every field and bound is under 2^23 (a base and an id are 23 bits, and
/// the header checks bounded `n` and `n_slots`), so only a field past its bound sets the top bit.
fn slots_malformed(slots: &[u8], n: u64, max_label: usize, n_slots: usize) -> bool {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2.
        return unsafe { slots_malformed_avx2(slots, n, max_label, n_slots) };
    }
    slots_malformed_with(slots, n, max_label, n_slots)
}

/// [`slots_malformed`], eight slots an instruction rather than four.
///
/// # Safety
/// The CPU must have AVX2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn slots_malformed_avx2(slots: &[u8], n: u64, max_label: usize, n_slots: usize) -> bool {
    slots_malformed_with(slots, n, max_label, n_slots)
}

/// Inlined into each entry point, so that each compiles it for its own instruction set.
#[inline(always)]
fn slots_malformed_with(slots: &[u8], n: u64, max_label: usize, n_slots: usize) -> bool {
    // The highest base whose row fits; unused when there are no slots.
    let last_base = n_slots.saturating_sub(max_label + 1) as u32;
    // All ones when there are no keys, which puts every id past it.
    let last_id = (n as u32).wrapping_sub(1);
    let mut stray = 0u32;
    for e in slots.chunks_exact(8) {
        let lo = u32::from_le_bytes(e[..4].try_into().expect("four bytes"));
        let hi = u32::from_le_bytes(e[4..].try_into().expect("four bytes"));
        let word = ((lo << 15) as i32 >> 31) as u32;
        let leaf = ((lo << 14) as i32 >> 31) as u32;
        let empty = if lo & LABEL_MASK as u32 == 0 {
            u32::MAX
        } else {
            0
        };
        let base = (lo >> BASE_SHIFT | hi << (32 - BASE_SHIFT)) & BASE_MASK as u32;
        let id = hi >> (ID_SHIFT - 32);
        // An id only where a key ends, a base only under an inner node, nothing in an empty slot
        // (one that says a key ends there is refused outright): a field past its bound sets the
        // top bit of the difference.
        let id_bound = word & last_id;
        let base_bound = !leaf & last_base & !empty;
        stray |=
            leaf & !word | word & empty | id_bound.wrapping_sub(id) | base_bound.wrapping_sub(base);
    }
    stray >> 31 != 0
}

/// The blob's header.
#[allow(clippy::too_many_arguments)]
fn header_bytes(
    n: usize,
    empty: Option<u64>,
    n_slots: usize,
    table: usize,
    supp: usize,
    max_label: usize,
    payload: u64,
) -> [u8; HEADER] {
    let mut h = [0u8; HEADER];
    h[0..4].copy_from_slice(MAGIC);
    h[4..12].copy_from_slice(&(n as u64).to_le_bytes());
    h[12..20].copy_from_slice(&empty.unwrap_or(u64::MAX).to_le_bytes());
    h[20..28].copy_from_slice(&(n_slots as u64).to_le_bytes());
    h[28..32].copy_from_slice(&(table as u32).to_le_bytes());
    h[32..36].copy_from_slice(&(supp as u32).to_le_bytes());
    h[36..40].copy_from_slice(&(max_label as u32).to_le_bytes());
    h[40..48].copy_from_slice(&payload.to_le_bytes());
    let check = crate::blob::hash_bytes(&h[..CHECKED]) as u32;
    h[CHECKED..].copy_from_slice(&check.to_le_bytes());
    h
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("four bytes"))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("eight bytes"))
}

impl DoubleArrayIndex {
    /// Build an index from a collection of strings. Duplicates are removed and the keys are
    /// sorted; the id of a key is its rank in byte order, as [`StringIndex`](crate::StringIndex)
    /// numbers the same keys.
    ///
    /// Refused, with a message naming the limit: more than 8 388 608 keys, more than 65 535
    /// distinct characters, or a trie that needs more than 8 388 608 slots — about four million
    /// Chinese words, fewer long Latin ones.
    ///
    /// ```
    /// use lexindex::DoubleArrayIndex;
    /// let idx = DoubleArrayIndex::build(["北京", "北京大学", "大学", "大学生"])?;
    /// assert_eq!(idx.id("大学"), Some(2));
    /// assert_eq!(idx.id("北"), None);
    /// # Ok::<(), lexindex::IndexError>(())
    /// ```
    pub fn build<I, S>(items: I) -> Result<Self, IndexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut keys: Vec<S> = items.into_iter().collect();
        // Keys that arrive strictly ascending are what the sort and the dedup would leave, and one
        // comparison a key finds out.
        if !keys.is_sorted_by(|a, b| a.as_ref() < b.as_ref()) {
            keys.sort_unstable_by(|a, b| a.as_ref().cmp(b.as_ref()));
            keys.dedup_by(|a, b| a.as_ref() == b.as_ref());
        }
        Self::build_ranked(&keys, None)
    }

    /// `keys` sorted and distinct; a key's id is its position. `threads` changes how long the
    /// placement takes, never what it places: `None` for as many as suit this machine.
    fn build_ranked<S: AsRef<str>>(keys: &[S], threads: Option<usize>) -> Result<Self, IndexError> {
        let n = keys.len();
        if n > MAX_KEYS {
            return Err(IndexError::Build(
                "double-array: more than 8 388 608 keys; ids are 23 bits",
            ));
        }
        let empty = keys
            .first()
            .is_some_and(|k| k.as_ref().is_empty())
            .then_some(0);

        // Every key's characters, decoded once.
        let mut cps: Vec<u32> = Vec::new();
        let mut starts: Vec<usize> = Vec::with_capacity(n + 1);
        for k in keys {
            starts.push(cps.len());
            cps.extend(k.as_ref().chars().map(u32::from));
        }
        starts.push(cps.len());

        // Labels: 1 for the most frequent character, ties by code point, so the same keys always
        // number the same way.
        let mut freq = vec![0u64; cps.iter().max().map_or(0, |&cp| cp as usize + 1)];
        for &cp in &cps {
            freq[cp as usize] += 1;
        }
        let mut chars: Vec<(u64, u32)> = freq
            .iter()
            .enumerate()
            .filter(|&(_, &f)| f > 0)
            .map(|(cp, &f)| (f, cp as u32))
            .collect();
        drop(freq);
        if chars.len() > MAX_ALPHABET {
            return Err(IndexError::Build(
                "double-array: more than 65 535 distinct characters; labels are 16 bits",
            ));
        }
        chars.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let max_label = chars.len();
        let table_len = chars
            .iter()
            .map(|&(_, cp)| cp)
            .filter(|&cp| cp < BMP)
            .max()
            .map_or(0, |cp| cp as usize + 1);
        let mut table = vec![0u16; table_len];
        let mut supp: Vec<(u32, u16)> = Vec::new();
        for (rank, &(_, cp)) in chars.iter().enumerate() {
            let label = (rank + 1) as u16;
            if cp < BMP {
                table[cp as usize] = label;
            } else {
                supp.push((cp, label));
            }
        }
        supp.sort_unstable();
        let label_of = |cp: u32| -> u16 {
            if cp < BMP {
                table[cp as usize]
            } else {
                supp[supp
                    .binary_search_by_key(&cp, |e| e.0)
                    .expect("a lexicon character")]
                .1
            }
        };

        let labels: Vec<u16> = cps.iter().map(|&cp| label_of(cp)).collect();
        drop(cps);
        let trie = Trie::build(&labels, &starts, usize::from(empty.is_some()));
        drop((labels, starts));

        let base = place(&trie, max_label, threads)?;
        let n_slots = if max_label == 0 {
            0
        } else {
            let top = base.iter().copied().max().unwrap_or(0) as usize;
            top + max_label + 1
        };
        if n_slots > MAX_SLOTS {
            return Err(IndexError::Build(
                "double-array: the trie needs more than 8 388 608 slots; bases are 23 bits",
            ));
        }

        let len = HEADER + 8 * n_slots + 2 * table_len + SUPP_ENTRY * supp.len();
        let mut blob = Pages::<u8>::zeroed(len);
        {
            let slots = &mut blob[HEADER..HEADER + 8 * n_slots];
            for v in 0..trie.label.len() {
                let b = base[v] as usize;
                for k in trie.kids(v) {
                    let c = trie.label[k];
                    let mut s = u64::from(c);
                    if trie.word[k] != NO_WORD {
                        s |= WORD | u64::from(trie.word[k]) << ID_SHIFT;
                    }
                    if trie.kids(k).is_empty() {
                        s |= LEAF;
                    } else {
                        s |= u64::from(base[k]) << BASE_SHIFT;
                    }
                    let at = 8 * (b + usize::from(c));
                    slots[at..at + 8].copy_from_slice(&s.to_le_bytes());
                }
            }
        }
        let mut at = HEADER + 8 * n_slots;
        for &l in &table {
            blob[at..at + 2].copy_from_slice(&l.to_le_bytes());
            at += 2;
        }
        for &(cp, l) in &supp {
            blob[at..at + 4].copy_from_slice(&cp.to_le_bytes());
            blob[at + 4..at + 8].copy_from_slice(&u32::from(l).to_le_bytes());
            at += SUPP_ENTRY;
        }
        let payload = crate::blob::hash_block(&blob[HEADER..]);
        blob[..HEADER].copy_from_slice(&header_bytes(
            n,
            empty,
            n_slots,
            table_len,
            supp.len(),
            max_label,
            payload,
        ));
        // The payload hash was just computed from these bytes; the walk over the slots still runs,
        // and holds the builder to what every load demands.
        Self::from_shared(SharedBytes::from_pages(blob), false)
    }

    /// Number of distinct keys.
    pub fn len(&self) -> usize {
        self.n
    }

    /// Whether the index has no keys.
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// The label of `cp`, or 0 if no key holds it.
    #[inline(always)]
    fn label(&self, table: *const u8, table_len: usize, cp: u32) -> u64 {
        if (cp as usize) < table_len {
            // SAFETY: entry `cp` is inside the table.
            u64::from(u16::from_le_bytes(unsafe {
                *table.add(2 * cp as usize).cast::<[u8; 2]>()
            }))
        } else {
            self.label_past_table(cp)
        }
    }

    #[cold]
    #[inline(never)]
    fn label_past_table(&self, cp: u32) -> u64 {
        self.supp
            .binary_search_by_key(&cp, |e| e.0)
            .map_or(0, |i| u64::from(self.supp[i].1))
    }

    /// Id of `key`, or `None` if absent.
    #[inline(always)]
    pub fn id(&self, key: &str) -> Option<u64> {
        let b = key.as_bytes();
        if b.is_empty() {
            return self.empty;
        }
        let (slots, n_slots) = (self.slots.as_ptr(), self.slots.len() / 8);
        let (table, table_len) = (self.table.as_ptr(), self.table.len() / 2);
        let mut base = 0usize;
        let mut i = 0;
        loop {
            // SAFETY: `key` is UTF-8 and `i` a character boundary inside it.
            let (cp, w) = unsafe { decode(b, i) };
            let x = self.label(table, table_len, cp);
            if x == 0 {
                return None;
            }
            // SAFETY: `base` is a row's, and every row's `max_label` slots past its base are
            // inside the array — `build` sizes it so, and every load checks it; `x <= max_label`.
            let v = unsafe { slot(slots, n_slots, base + x as usize) };
            if v & LABEL_MASK != x {
                return None;
            }
            i += w;
            if i == b.len() {
                return (v & WORD != 0).then_some(v >> ID_SHIFT);
            }
            if v & LEAF != 0 {
                return None;
            }
            base = ((v >> BASE_SHIFT) & BASE_MASK) as usize;
        }
    }

    /// Whether `key` is present.
    pub fn contains(&self, key: &str) -> bool {
        self.id(key).is_some()
    }

    /// Every key that is a **prefix of `query`**, shortest first, with its id. The empty key, if
    /// the index holds it, is a prefix of everything and comes first.
    ///
    /// ```
    /// use lexindex::DoubleArrayIndex;
    /// let idx = DoubleArrayIndex::build(["北京", "北京大学", "大学"])?;
    /// assert_eq!(
    ///     idx.common_prefix("北京大学生"),
    ///     [("北京".to_string(), 0), ("北京大学".to_string(), 1)]
    /// );
    /// assert_eq!(idx.longest_prefix("北京大学生"), Some(("北京大学".to_string(), 1)));
    /// # Ok::<(), lexindex::IndexError>(())
    /// ```
    pub fn common_prefix(&self, query: &str) -> Vec<(String, u64)> {
        let mut found = Vec::new();
        self.for_each_common_prefix(query, |end, id| found.push((query[..end].to_owned(), id)));
        found
    }

    /// The longest key that is a prefix of `query`, or `None` if no key is — the match a
    /// longest-match tokeniser takes. See [`common_prefix`](Self::common_prefix).
    pub fn longest_prefix(&self, query: &str) -> Option<(String, u64)> {
        let mut last = None;
        self.for_each_common_prefix(query, |end, id| last = Some((end, id)));
        last.map(|(end, id)| (query[..end].to_owned(), id))
    }

    /// [`common_prefix`](Self::common_prefix) with nothing allocated: `f(end, id)` for every key
    /// that is a prefix of `query`, shortest first, where the key is `&query[..end]`. The walk
    /// ends where no key continues, so the query can be the whole rest of a text.
    ///
    /// ```
    /// use lexindex::DoubleArrayIndex;
    /// let idx = DoubleArrayIndex::build(["a", "ap", "apple", "b"])?;
    /// let mut found = Vec::new();
    /// idx.for_each_common_prefix("apples", |end, id| found.push((end, id)));
    /// assert_eq!(found, [(1, 0), (2, 1), (5, 2)]);
    /// # Ok::<(), lexindex::IndexError>(())
    /// ```
    #[inline(always)]
    pub fn for_each_common_prefix(&self, query: &str, mut f: impl FnMut(usize, u64)) {
        if let Some(id) = self.empty {
            f(0, id);
        }
        let b = query.as_bytes();
        let (slots, n_slots) = (self.slots.as_ptr(), self.slots.len() / 8);
        let (table, table_len) = (self.table.as_ptr(), self.table.len() / 2);
        let mut base = 0usize;
        let mut i = 0;
        while i < b.len() {
            // SAFETY: `query` is UTF-8 and `i` a character boundary inside it.
            let (cp, w) = unsafe { decode(b, i) };
            let x = self.label(table, table_len, cp);
            if x == 0 {
                return;
            }
            // SAFETY: as in `id`.
            let v = unsafe { slot(slots, n_slots, base + x as usize) };
            if v & LABEL_MASK != x {
                return;
            }
            i += w;
            if v & WORD != 0 {
                f(i, v >> ID_SHIFT);
            }
            if v & LEAF != 0 {
                return;
            }
            base = ((v >> BASE_SHIFT) & BASE_MASK) as usize;
        }
    }

    /// Every key occurring in `text`, as `f(start, end, id)` with the key `&text[start..end]`:
    /// starts ascending, and within a start shortest first. The empty key, if the index holds it,
    /// is not reported.
    ///
    /// The whole-text form of [`for_each_common_prefix`](Self::for_each_common_prefix) that a
    /// dictionary segmenter runs at every character. Each character is decoded and looked up once,
    /// rather than once for every walk that reaches it.
    ///
    /// ```
    /// use lexindex::DoubleArrayIndex;
    /// let idx = DoubleArrayIndex::build(["北京", "北京大学", "大学", "大学生"])?;
    /// let mut found = Vec::new();
    /// idx.for_each_occurrence("北京大学生", |start, end, id| found.push((start, end, id)));
    /// assert_eq!(found, [(0, 6, 0), (0, 12, 1), (6, 12, 2), (6, 15, 3)]);
    /// # Ok::<(), lexindex::IndexError>(())
    /// ```
    #[inline]
    pub fn for_each_occurrence(&self, text: &str, mut f: impl FnMut(usize, usize, u64)) {
        self.occurrences(text, |_, _, start, end, id| f(start, end, id));
    }

    /// [`for_each_occurrence`](Self::for_each_occurrence) as `f(start_char, end_char, id)`, the
    /// offsets a Python `str` is indexed by.
    #[cfg(feature = "python")]
    pub(crate) fn for_each_occurrence_in_chars(
        &self,
        text: &str,
        mut f: impl FnMut(usize, usize, u64),
    ) {
        self.occurrences(text, |p, j, _, _, id| f(p, j, id));
    }

    /// The occurrence walk, reporting every match in characters and in bytes: `f(first
    /// character, one past the last, start byte, end byte, id)`.
    #[inline(always)]
    fn occurrences(&self, text: &str, f: impl FnMut(usize, usize, usize, usize, u64)) {
        if text.len() <= STACK_TEXT {
            let mut labels = [MaybeUninit::<u16>::uninit(); STACK_TEXT + 1];
            let mut ends = [MaybeUninit::<usize>::uninit(); STACK_TEXT + 1];
            self.occurrences_with(text, &mut labels, &mut ends, f);
        } else {
            let mut labels = Vec::<u16>::with_capacity(text.len() + 1);
            let mut ends = Vec::<usize>::with_capacity(text.len() + 1);
            self.occurrences_with(
                text,
                labels.spare_capacity_mut(),
                ends.spare_capacity_mut(),
                f,
            );
        }
    }

    /// The walk over buffers of at least `text.len() + 1` entries each.
    #[inline(always)]
    fn occurrences_with(
        &self,
        text: &str,
        labels: &mut [MaybeUninit<u16>],
        ends: &mut [MaybeUninit<usize>],
        mut f: impl FnMut(usize, usize, usize, usize, u64),
    ) {
        let b = text.as_bytes();
        assert!(labels.len() > b.len() && ends.len() > b.len());
        let (table, table_len) = (self.table.as_ptr(), self.table.len() / 2);
        ends[0].write(0);
        let mut n = 0;
        let mut i = 0;
        while i < b.len() {
            // SAFETY: `text` is UTF-8 and `i` a character boundary inside it; a character is a
            // byte at least, so `n < i + 1 <= b.len()`, inside both buffers by the assert.
            unsafe {
                let (cp, w) = decode(b, i);
                // Written as `u16`: every label is, and the table stores them so.
                labels
                    .get_unchecked_mut(n)
                    .write(self.label(table, table_len, cp) as u16);
                i += w;
                n += 1;
                ends.get_unchecked_mut(n).write(i);
            }
        }
        // Every walk ends on this label at the latest.
        labels[n].write(0);
        // SAFETY: the first `n + 1` entries of both are written above.
        let (labels, ends) = unsafe {
            (
                std::slice::from_raw_parts(labels.as_ptr().cast::<u16>(), n + 1),
                std::slice::from_raw_parts(ends.as_ptr().cast::<usize>(), n + 1),
            )
        };
        let (slots, n_slots) = (self.slots.as_ptr(), self.slots.len() / 8);
        for p in 0..n {
            let mut base = 0usize;
            let mut j = p;
            loop {
                // SAFETY: a walk from `p` stops at the final 0 label at the latest, so `j <= n`.
                let x = u64::from(unsafe { *labels.get_unchecked(j) });
                if x == 0 {
                    break;
                }
                // SAFETY: as in `id`.
                let v = unsafe { slot(slots, n_slots, base + x as usize) };
                if v & LABEL_MASK != x {
                    break;
                }
                j += 1;
                if v & WORD != 0 {
                    // SAFETY: `p < j <= n`, and `ends` has `n + 1` entries.
                    let (start, end) = unsafe { (*ends.get_unchecked(p), *ends.get_unchecked(j)) };
                    f(p, j, start, end, v >> ID_SHIFT);
                }
                if v & LEAF != 0 {
                    break;
                }
                base = ((v >> BASE_SHIFT) & BASE_MASK) as usize;
            }
        }
    }

    /// Serialise to `[magic "BDA1"][n u64][empty u64][slots u64][table u32][supp u32]
    /// [max_label u32][payload u64][reserved 12, zero][check u32][slots][code table]
    /// [supplementary characters]`,
    /// all little-endian. `check` is a hash of the header bytes before it and `payload` a hash of
    /// everything after the header.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.blob.to_vec()
    }

    /// Length of the [`to_bytes`](Self::to_bytes) blob in bytes, without producing it.
    pub fn serialized_len(&self) -> usize {
        self.blob.len()
    }

    /// What a mapped load holds on the heap: the characters past the Basic Multilingual Plane.
    pub(crate) fn held(&self) -> usize {
        self.supp.len() * size_of::<(u32, u16)>()
    }

    /// The blob's bytes of slots, which is what [`plan`](crate::plan) scales with the corpus.
    pub(crate) fn slot_bytes(&self) -> usize {
        self.slots.len()
    }

    /// Reconstruct from [`DoubleArrayIndex::to_bytes`] output.
    ///
    /// Safe on arbitrary bytes: besides the framing and both checksums, the load walks every slot
    /// and refuses a blob in which one names a base whose row runs past the array or an id past
    /// the end, so a crafted blob answers wrong ids, never out-of-range ones, and the walks read
    /// without a bounds check. The walk is one pass over the slots: `load_mmap`, which is the
    /// mapping and this walk, takes 0.70 ms on jieba's 349 045-word lexicon.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, IndexError> {
        Self::from_shared(SharedBytes::copy_of(bytes), true)
    }

    /// Write the index to `path` — the same bytes as [`to_bytes`](Self::to_bytes).
    pub fn save(&self, path: impl AsRef<std::path::Path>) -> Result<(), IndexError> {
        crate::blob::write_atomically_with(path.as_ref(), |w| {
            Ok(std::io::Write::write_all(w, self.blob.as_ref())?)
        })
    }

    /// Load an index previously written with [`DoubleArrayIndex::save`]. Safe on any file — see
    /// [`from_bytes`](Self::from_bytes).
    pub fn load(path: impl AsRef<std::path::Path>) -> Result<Self, IndexError> {
        Self::from_shared(SharedBytes::from_owned(std::fs::read(path)?), true)
    }

    /// Memory-map the file and read the slots where they lie. Skips the payload checksum
    /// [`load`](Self::load) verifies, but not the walk over the slots, which is what lets the
    /// queries read without a bounds check.
    ///
    /// # Safety
    /// The file must not be modified or truncated by any process while the returned index is
    /// alive, because the index borrows the mapping. A crafted file is *not* undefined behaviour
    /// here — it is merely wrong. See [`StringIndex::load_mmap`](crate::StringIndex::load_mmap)
    /// for the full contract.
    #[cfg(feature = "mmap")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mmap")))]
    pub unsafe fn load_mmap(path: impl AsRef<std::path::Path>) -> Result<Self, IndexError> {
        let file = std::fs::File::open(path)?;
        // SAFETY: forwarded from this function's own contract.
        let mmap = unsafe { memmap2::Mmap::map(&file)? };
        Self::from_shared(SharedBytes::from_mmap(std::sync::Arc::new(mmap)), false)
    }

    /// Load `bytes` both ways and query what loaded; `true` if the checked way did. For the
    /// libFuzzer target in `fuzz/`, which cannot reach the loader's internals: see the
    /// `lexindex::fuzzing` module.
    ///
    /// The probes are spelled from the blob's own characters, so that the walks go past the root:
    /// every id inside `[0, n)`, every match ending on a character boundary after the one before
    /// it, the occurrence walk agreeing with the prefix walk from every character, and the blob
    /// written back byte for byte.
    #[cfg(feature = "fuzzing")]
    pub(crate) fn fuzz_load_and_query(bytes: &[u8]) -> bool {
        let checked = Self::from_bytes(bytes).ok();
        let framed = Self::from_shared(SharedBytes::copy_of(bytes), false).ok();
        assert!(
            checked.is_none() || framed.is_some(),
            "the framing is the checked path's"
        );
        for idx in checked.iter().chain(&framed) {
            assert_eq!(
                idx.to_bytes(),
                bytes,
                "the blob is not written back as read"
            );
            let n = idx.len() as u64;
            let table = idx.table.as_ref();
            let mut chars: Vec<char> = (0..table.len() / 2)
                .filter(|&cp| table[2 * cp] | table[2 * cp + 1] != 0)
                .filter_map(|cp| char::from_u32(cp as u32))
                .chain(idx.supp.iter().filter_map(|&(cp, _)| char::from_u32(cp)))
                .take(48)
                .collect();
            chars.push('\u{10FFFF}');
            let mut probes: Vec<String> = vec![String::new(), chars.iter().collect()];
            for &a in &chars {
                probes.push(a.to_string());
                for &b in chars.iter().take(6) {
                    probes.push([a, b, a].iter().collect());
                }
            }
            for q in &probes {
                assert!(idx.id(q).is_none_or(|id| id < n), "id({q:?})");
                let mut prefixes = Vec::new();
                idx.for_each_common_prefix(q, |end, id| prefixes.push((end, id)));
                let mut last = None;
                for &(end, id) in &prefixes {
                    assert!(
                        id < n && q.is_char_boundary(end),
                        "prefix ({end}, {id}) of {q:?}"
                    );
                    assert!(
                        last.is_none_or(|l| l < end || (l == 0 && end == 0)),
                        "order in {q:?}"
                    );
                    last = Some(end);
                }
                let mut want = Vec::new();
                for (start, _) in q.char_indices() {
                    idx.for_each_common_prefix(&q[start..], |end, id| {
                        if end > 0 {
                            want.push((start, start + end, id));
                        }
                    });
                }
                let mut got = Vec::new();
                idx.for_each_occurrence(q, |start, end, id| got.push((start, end, id)));
                assert_eq!(got, want, "occurrences in {q:?}");
            }
        }
        checked.is_some()
    }

    /// The framing of `bytes`, validated, and every slot checked — see
    /// [`from_bytes`](Self::from_bytes).
    fn from_shared(blob: SharedBytes, verify_payload: bool) -> Result<Self, IndexError> {
        let bytes: &[u8] = &blob;
        if bytes.len() < HEADER || &bytes[0..4] != MAGIC {
            return Err(IndexError::Format("bad magic or truncated header"));
        }
        if u32_at(bytes, CHECKED) != crate::blob::hash_bytes(&bytes[..CHECKED]) as u32 {
            return Err(IndexError::Format("header checksum mismatch"));
        }
        if bytes[RESERVED..CHECKED].iter().any(|&b| b != 0) {
            return Err(IndexError::Format(
                "double-array: reserved header bytes set",
            ));
        }
        let n = u64_at(bytes, 4);
        let empty = u64_at(bytes, 12);
        let n_slots = u64_at(bytes, 20);
        let table_len = u32_at(bytes, 28) as usize;
        let supp_len = u32_at(bytes, 32) as usize;
        let max_label = u32_at(bytes, 36) as usize;
        if n > MAX_KEYS as u64 {
            return Err(IndexError::Format(
                "double-array: more keys than ids can name",
            ));
        }
        let n = n as usize;
        let empty = match empty {
            u64::MAX => None,
            id if id < n as u64 => Some(id),
            _ => {
                return Err(IndexError::Format(
                    "double-array: the empty key's id is past the end",
                ));
            }
        };
        if n_slots > MAX_SLOTS as u64 {
            return Err(IndexError::Format(
                "double-array: more slots than bases can name",
            ));
        }
        let n_slots = n_slots as usize;
        if table_len > BMP as usize || supp_len > 0x11_0000 - BMP as usize {
            return Err(IndexError::Format(
                "double-array: code table length out of range",
            ));
        }
        if max_label > MAX_ALPHABET
            || (max_label == 0) != (n_slots == 0)
            || max_label >= n_slots.max(1)
        {
            return Err(IndexError::Format("double-array: label range out of range"));
        }
        // Every length is bounded above, so none of these sums can overflow.
        let table_at = HEADER + 8 * n_slots;
        let supp_at = table_at + 2 * table_len;
        if bytes.len() != supp_at + SUPP_ENTRY * supp_len {
            return Err(IndexError::Format(
                "double-array: section lengths do not meet the blob's",
            ));
        }
        if verify_payload && u64_at(bytes, 40) != crate::blob::hash_block(&bytes[HEADER..]) {
            return Err(IndexError::Format("payload checksum mismatch"));
        }
        let widest = bytes[table_at..supp_at]
            .chunks_exact(2)
            .map(|e| u16::from_le_bytes(e.try_into().expect("two bytes")))
            .fold(0, u16::max);
        if usize::from(widest) > max_label {
            return Err(IndexError::Format(
                "double-array: a code-table label past the largest",
            ));
        }
        let mut supp = Vec::with_capacity(supp_len);
        for e in bytes[supp_at..].chunks_exact(SUPP_ENTRY) {
            let (cp, label) = (u32_at(e, 0), u32_at(e, 4));
            let ascending = supp.last().is_none_or(|&(prev, _)| prev < cp);
            if !(BMP..0x11_0000).contains(&cp) || !ascending {
                return Err(IndexError::Format(
                    "double-array: supplementary characters out of range or order",
                ));
            }
            if label == 0 || label as usize > max_label {
                return Err(IndexError::Format(
                    "double-array: a supplementary label out of range",
                ));
            }
            supp.push((cp, label as u16));
        }
        if slots_malformed(&bytes[HEADER..table_at], n as u64, max_label, n_slots) {
            return Err(IndexError::Format(
                "double-array: a slot names a row past the array or an id past the end, or holds \
                 bits no build sets",
            ));
        }
        let slots = blob.subslice(HEADER, table_at).expect("inside the blob");
        let table = blob.subslice(table_at, supp_at).expect("inside the blob");
        Ok(Self {
            blob,
            slots,
            table,
            supp: supp.into_boxed_slice(),
            n,
            empty,
        })
    }
}

impl std::fmt::Debug for DoubleArrayIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DoubleArrayIndex")
            .field("len", &self.n)
            .field("bytes", &self.serialized_len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StringIndex;

    /// Every shape the build and the walks have a case for: the empty key, NUL, one to four bytes
    /// a character, the planes past the first, keys that are prefixes of keys, a lone leaf under
    /// the root.
    fn keys() -> Vec<String> {
        [
            "",
            "\0",
            "a",
            "ab",
            "abc",
            "abd",
            "b",
            "é",
            "éa",
            "北",
            "北京",
            "北京大学",
            "大学",
            "大学生",
            "学生",
            "生",
            "😀",
            "😀😀",
            "𠀀",
            "𠀀北",
            "a😀",
            "北a",
            "zzz",
            "\u{FFFF}",
            "\u{10FFFF}",
            "日本語",
            "日本",
            "本",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    fn texts() -> Vec<String> {
        [
            "",
            "北京大学生",
            "abcde",
            "x北京y大学z",
            "😀😀😀𠀀北京",
            "\0a\0ab",
            "日本語の本",
            "\u{FFFF}\u{10FFFF}",
            "ééa",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    fn prefixes_by_string_index(s: &StringIndex, q: &str) -> Vec<(usize, u64)> {
        let mut out = Vec::new();
        s.for_each_common_prefix(q, |end, id| out.push((end, id)));
        out
    }

    fn check(keys: &[String], queries: &[String]) {
        let da = DoubleArrayIndex::build(keys).unwrap();
        let si = StringIndex::build(keys).unwrap();
        assert_eq!(da.len(), si.len());
        let mut all: Vec<String> = queries.to_vec();
        for k in keys {
            all.push(k.clone());
            all.push(format!("{k}x"));
            all.push(format!("{k}北"));
            all.push(format!("{k}😀"));
            let mut cut = k.clone();
            cut.pop();
            all.push(cut);
        }
        for q in &all {
            assert_eq!(da.id(q), si.id(q), "id of {q:?}");
            assert_eq!(da.contains(q), si.contains(q));
            let mut got = Vec::new();
            da.for_each_common_prefix(q, |end, id| got.push((end, id)));
            assert_eq!(got, prefixes_by_string_index(&si, q), "prefixes of {q:?}");
            assert_eq!(da.common_prefix(q), si.common_prefix(q));
            assert_eq!(da.longest_prefix(q), si.longest_prefix(q));
            // Occurrences: the prefix walk from every character, the empty key left out.
            let mut want = Vec::new();
            for (start, _) in q.char_indices() {
                for (end, id) in prefixes_by_string_index(&si, &q[start..]) {
                    if end > 0 {
                        want.push((start, start + end, id));
                    }
                }
            }
            let mut got = Vec::new();
            da.for_each_occurrence(q, |start, end, id| got.push((start, end, id)));
            assert_eq!(got, want, "occurrences in {q:?}");
        }
    }

    #[test]
    fn agrees_with_string_index() {
        check(&keys(), &texts());
        // Without the empty key, and with it alone.
        let rest: Vec<String> = keys().into_iter().filter(|k| !k.is_empty()).collect();
        check(&rest, &texts());
        check(&[String::new()], &texts());
        check(&[], &texts());
        // A text past the stack buffers.
        let long: String = std::iter::repeat_n("北京大学生😀abc", 40).collect();
        assert!(long.len() > STACK_TEXT);
        check(&keys(), &[long]);
    }

    /// A trie wide enough to be placed in parallel, and its alphabet's size.
    ///
    /// Keys of one to four characters drawn from 2 048, skewed, so that rows run from one child to
    /// hundreds; and keys of three under 4 096 two-character prefixes, so that there are rows of a
    /// few children enough for the placement to run in parallel.
    fn wide_trie() -> (Trie, usize) {
        let (t, max_label) = skewed_trie(20_000, 2048, 64);
        let wide = (1..t.label.len()).filter(|&v| t.kids(v).len() > 1).count();
        assert!(wide >= PARALLEL_ROWS, "{wide} wide rows");
        assert!(max_label >= PARALLEL_LABELS, "{max_label} labels");
        (t, max_label)
    }

    /// The trie over `n` keys of one to four characters drawn from `alphabet`, skewed, and `n` of
    /// three under `prefixes`² two-character prefixes; and its alphabet's size.
    fn skewed_trie(n: usize, alphabet: u64, prefixes: u64) -> (Trie, usize) {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let char = |c: u64| char::from_u32(0x4E00 + c as u32).unwrap();
        let mut keys: Vec<String> = (0..n)
            .map(|_| {
                let len = 1 + next() % 4;
                (0..len)
                    .map(|_| char((next() % alphabet).min(next() % alphabet)))
                    .collect()
            })
            .collect();
        keys.extend((0..n).map(|_| {
            [next() % prefixes, next() % prefixes, next() % alphabet]
                .map(char)
                .iter()
                .collect()
        }));
        keys.sort_unstable();
        keys.dedup();
        let mut chars: Vec<char> = keys.iter().flat_map(|k| k.chars()).collect();
        chars.sort_unstable();
        chars.dedup();
        let (mut labels, mut starts) = (Vec::new(), Vec::new());
        for k in &keys {
            starts.push(labels.len());
            labels.extend(
                k.chars()
                    .map(|c| chars.binary_search(&c).unwrap() as u16 + 1),
            );
        }
        starts.push(labels.len());
        (Trie::build(&labels, &starts, 0), chars.len())
    }

    /// `place` takes the AVX2 copy where the CPU has one; the baseline copy places every row alike,
    /// and so does every thread count, by the team and by the pipeline, in either copy.
    #[test]
    fn every_instruction_set_and_thread_count_places_alike() {
        // On a busy machine the team disbands within a few rows, and the serial search, which it
        // repeats, places the rest: kept together, it places every row.
        FAULT.with(|f| {
            f.set(Fault {
                patient: true,
                ..Fault::NONE
            });
        });
        let (t, max_label) = wide_trie();
        let want = place_with(&t, max_label, Some(1), false, TEAM).unwrap();
        assert_eq!(place(&t, max_label, Some(1)).unwrap(), want);
        for threads in [2, 3, 8] {
            assert_eq!(
                place(&t, max_label, Some(threads)).unwrap(),
                want,
                "{threads} threads"
            );
            for team in [true, false] {
                for avx2 in [false, true] {
                    assert_eq!(
                        place_with(&t, max_label, Some(threads), avx2, team).unwrap(),
                        want,
                        "{threads} threads, team {team}, AVX2 {avx2}"
                    );
                }
            }
        }
        assert_eq!(TEAMS.with(std::cell::Cell::get).1, 0, "teams disbanded");
    }

    /// As [`every_instruction_set_and_thread_count_places_alike`], over a trie small enough for
    /// Miri, placed in parallel all the same: every thread count places it as one thread does, by
    /// the team and by the pipeline, the team kept together and left to disband — under an
    /// interpreter its helpers stall.
    #[test]
    fn a_small_trie_placed_in_parallel_places_alike() {
        let (t, max_label) = skewed_trie(150, 48, 6);
        let team_rows = (1..t.label.len())
            .filter(|&v| t.kids(v).len() >= TEAM_MIN)
            .count();
        assert!(team_rows >= 16, "{team_rows} rows for the team");
        let want = place_with(&t, max_label, Some(1), false, TEAM).unwrap();
        for patient in [true, false] {
            FAULT.with(|f| {
                f.set(Fault {
                    patient,
                    any_width: true,
                    ..Fault::NONE
                });
            });
            for threads in [2, 3, 8] {
                for team in [true, false] {
                    assert_eq!(
                        place_with(&t, max_label, Some(threads), false, team).unwrap(),
                        want,
                        "{threads} threads, team {team}, patient {patient}"
                    );
                }
            }
        }
    }

    /// The bases a placement gave, `None` if it refused, and its thread's [`TEAMS`].
    type Placed = (Option<Vec<u32>>, (usize, usize));

    /// What `place_with` over `t` with 8 threads placed on a thread of its own, `fault` injected;
    /// `None` if it panicked. This panics if it is still running after five minutes, that is if it
    /// hung.
    fn placed_with_fault(
        t: &std::sync::Arc<Trie>,
        max_label: usize,
        team: bool,
        fault: Fault,
    ) -> Option<Placed> {
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::sync::Arc::clone(t);
        std::thread::spawn(move || {
            FAULT.with(|f| f.set(fault));
            let placed = place_with(&t, max_label, Some(8), false, team).ok();
            tx.send((placed, TEAMS.with(std::cell::Cell::get))).ok();
        });
        match rx.recv_timeout(std::time::Duration::from_secs(300)) {
            Ok(placed) => Some(placed),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("the placement hung (team {team})")
            }
        }
    }

    /// A helper the OS refuses to start makes `Scope::spawn` panic: the helpers already started
    /// must stop, so that the scope can end and the panic reach the caller.
    #[test]
    fn a_helper_that_cannot_start_ends_the_placement_rather_than_hangs_it() {
        let (t, max_label) = wide_trie();
        let t = std::sync::Arc::new(t);
        for team in [false, true] {
            let fault = Fault {
                refuse: 3,
                ..Fault::NONE
            };
            assert_eq!(placed_with_fault(&t, max_label, team, fault), None);
        }
    }

    /// A team helper that panics while it counts in `active` must still leave it, or the calling
    /// thread waits for it for ever. Should the helper never find a job open, the build ends well.
    #[test]
    fn a_team_helper_that_panics_in_a_job_ends_the_placement_rather_than_hangs_it() {
        let (t, max_label) = wide_trie();
        let t = std::sync::Arc::new(t);
        let fault = Fault {
            panic: 1,
            ..Fault::NONE
        };
        assert!(!matches!(
            placed_with_fault(&t, max_label, true, fault),
            Some((None, _))
        ));
    }

    /// A helper the OS keeps putting aside inside a job holds up every row it searches, until the
    /// team disbands; the serial search places the rest, alike.
    #[test]
    fn a_team_whose_helper_keeps_stalling_disbands_and_places_alike() {
        let (t, max_label) = wide_trie();
        let want = place_with(&t, max_label, Some(1), false, true).unwrap();
        let t = std::sync::Arc::new(t);
        let fault = Fault {
            stall: 2,
            ..Fault::NONE
        };
        let (placed, (_, disbanded)) = placed_with_fault(&t, max_label, true, fault).unwrap();
        assert_eq!(placed.unwrap(), want);
        assert_eq!(disbanded, 1);
    }

    /// Helpers park while the calling thread goes on alone for long, and the next job wakes them:
    /// the placement ends, alike.
    #[test]
    fn parked_helpers_wake_for_the_next_job_and_place_alike() {
        let (t, max_label) = wide_trie();
        let want = place_with(&t, max_label, Some(1), false, true).unwrap();
        let t = std::sync::Arc::new(t);
        let fault = Fault {
            pause: 3,
            ..Fault::NONE
        };
        let (placed, (woken, _)) = placed_with_fault(&t, max_label, true, fault).unwrap();
        assert_eq!(placed.unwrap(), want);
        assert!(woken >= 3, "{woken} jobs woke parked helpers");
    }

    #[test]
    fn placement_takes_a_thread_a_core_but_one_and_at_most_eight() {
        for (cores, threads) in [
            (0, 1),
            (1, 1),
            (2, 1),
            (3, 2),
            (4, 3),
            (8, 7),
            (9, 8),
            (16, 8),
            (64, 8),
        ] {
            assert_eq!(placement_threads(cores), threads, "{cores} cores");
        }
    }

    #[test]
    fn the_cores_counted_are_among_the_cpus_this_thread_may_use() {
        let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let cores = physical_cores();
        assert!((1..=cpus).contains(&cores), "{cores} cores of {cpus} CPUs");
        #[cfg(target_os = "linux")]
        {
            assert_eq!(cpu_list("0-3,8,10-11\n"), Some(vec![0, 1, 2, 3, 8, 10, 11]));
            assert_eq!(cpu_list("5"), Some(vec![5]));
            for bad in ["", "3-1", "1,", "a", "-1", "0-65536"] {
                assert_eq!(cpu_list(bad), None, "{bad:?}");
            }
        }
    }

    /// The row the crafted states below place: labels 1, 2 and 3, of an alphabet of 4.
    const ROW: [u16; 3] = [1, 2, 3];
    const KEY: Key = Key { pair: 0, set: 0 };

    fn limits(last_word: usize) -> Limits {
        Limits {
            span: WINDOW,
            last_word,
            max_label: 4,
        }
    }

    /// A state whose slots below word 61 are all in use but `free`, and whose rows of [`ROW`]'s
    /// labels start their searches at slot `floor`, the set's floor — above the lowest free slot,
    /// so that they learn no other floor.
    fn crafted(free: &[usize], floor: usize) -> State {
        let below = 64 * 61;
        let keys = Keys {
            of: vec![KEY],
            pairs: 1,
            sets: 1,
        };
        let mut o = Occupancy::new(4);
        for s in (0..below).filter(|s| !free.contains(s)) {
            o.take(s);
        }
        let mut floors = Floors::new(4, &keys);
        floors.all[0] = floor;
        State {
            o,
            floors,
            lo: 0,
            top: below - 1,
            used: below - free.len(),
            singles: 0,
        }
    }

    /// The serial search refuses once the round that would hold the fit opens past the last word
    /// a base can use, though a round opening at or below it can return a fit up to 31 words past
    /// it. Round starts depend on where a search began, so a helper's fit there, listed or found
    /// by the search resumed past its round, is one the serial search may never reach.
    #[test]
    fn validate_refuses_a_fit_past_the_rounds_the_serial_search_opens() {
        let mut rel = Vec::new();
        relative(&ROW, &mut rel);
        // Listed: the helper's round from word 20 lists fits at words 20 and 51. A row placed
        // meanwhile takes word 20's, and the serial round from slot 1 280 then opens at word 51,
        // past the last word, 40.
        // Resumed: the helper's round from word 10 lists word 10's fit and ends at word 42. Once
        // that fit is taken, the serial rounds open at words 12 and 61, the second past the last
        // word, 45; the search resumed at word 42 opens at word 43 and reaches the fit at word 61.
        for (last_word, floor, free, listed) in [
            (
                40,
                1280,
                vec![5, 1280, 1281, 1282, 3264, 3265, 3266],
                vec![1280, 3264],
            ),
            (45, 640, vec![5, 640, 641, 642, 768, 2752], vec![640]),
        ] {
            let lim = limits(last_word);
            let old = crafted(&free, floor);
            let (es, f) = old.speculate(&ROW, KEY, &rel, lim);
            assert_eq!(f.fits[..f.n], listed);
            let mut now = old.clone();
            now.commit(&ROW, KEY, f.fits[0], None, None, 4).unwrap();
            assert!(now.clone().search_row(&ROW, KEY, &rel, lim).is_err());
            assert_eq!(
                now.validate(&ROW, KEY, &rel, lim, es, f),
                None,
                "last word {last_word}"
            );
        }
    }

    /// The same for the team: from word 20 the serial rounds open at words 25 and 60, the second
    /// past the last word, 55; the team's second block opens at word 52 and reaches the fit at
    /// word 60.
    #[test]
    fn the_team_refuses_a_fit_past_the_rounds_the_serial_search_opens() {
        // Node 1 is a row of `ROW`'s labels.
        let t = Trie::build(&[4, 1, 4, 2, 4, 3], &[0, 2, 4, 6], 0);
        assert_eq!(t.label[t.kids(1)], ROW);
        let lim = limits(55);
        let s = crafted(&[5, 1600, 3328, 3840, 3841, 3842], 1280);
        let mut rel = Vec::new();
        relative(&ROW, &mut rel);
        assert!(s.clone().search_row(&ROW, KEY, &rel, lim).is_err());
        for threads in [1, 2, 8] {
            for avx2 in [false, true] {
                let mut p = Placer {
                    t: &t,
                    lim,
                    s: s.clone(),
                    base: vec![0; t.label.len()],
                };
                assert!(
                    Team::run(&mut p, &[1], &[KEY], threads, avx2).is_err(),
                    "{threads} threads, AVX2 {avx2}"
                );
            }
        }
    }

    /// `validate` against a helper's search in a snapshot up to 15 rows old answers what the
    /// serial search does now, or nothing: by a fit the helper listed, and by the search resumed
    /// past its round.
    #[test]
    fn validate_answers_as_the_serial_search_from_an_older_state() {
        let (t, max_label) = wide_trie();
        let mut rows: Vec<u32> = (1..t.label.len() as u32)
            .filter(|&v| t.kids(v as usize).len() > 1)
            .collect();
        rows.sort_by_key(|&v| std::cmp::Reverse(t.kids(v as usize).len()));
        let singles = (1..t.label.len()).filter(|&v| t.kids(v).len() == 1).count();
        let lim = Limits {
            span: WINDOW.max(4 * max_label),
            last_word: (MAX_SLOTS - max_label) / 64,
            max_label,
        };
        let keys = Keys::new(&t, &rows);
        let mut s = State::new(&t, max_label, &keys, singles);
        let mut old = s.clone();
        let mut rel = Vec::new();
        let (mut listed, mut resumed, mut refused) = (0, 0, 0);
        for (j, (&v, &key)) in rows.iter().zip(&keys.of).enumerate() {
            if j % 16 == 0 {
                old = s.clone();
            }
            let labels = &t.label[t.kids(v as usize)];
            relative(labels, &mut rel);
            let (es, f) = old.speculate(labels, key, &rel, lim);
            let got = s.validate(labels, key, &rel, lim, es, f);
            let want = s.search_row(labels, key, &rel, lim).unwrap();
            match got {
                None => refused += 1,
                Some(got) => {
                    assert_eq!(got, want, "row {j}");
                    if f.fits[..f.n].contains(&got.0) {
                        listed += 1;
                    } else {
                        resumed += 1;
                    }
                }
            }
            s.commit(labels, key, want.0, want.1, want.2, max_label)
                .unwrap();
        }
        assert!(
            listed > 0 && resumed > 0,
            "{listed} listed, {resumed} resumed, {refused} refused"
        );
    }

    #[test]
    fn a_wide_row_searches_no_further_than_the_window_once_it_applies() {
        // 2^17 strings of 4 to 12 characters out of 3 000: the exact lowest fit searched 75 rounds
        // a wide row here and 152 at twice the keys; inside the window a row's search crosses at
        // most the window's words, and the fit above the top is the first base it tries.
        let mut x = 0x5CA1_E5CA_1E5C_A1E5u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let keys: Vec<String> = (0..1 << 17)
            .map(|_| {
                (0..4 + next() % 9)
                    .map(|_| char::from_u32(0x4E00 + (next() % 3000) as u32).unwrap())
                    .collect()
            })
            .collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        sorted.dedup();
        // On one thread: a search counts its rounds on the thread it runs on.
        WORK.with(|w| w.set((0, 0)));
        let idx = DoubleArrayIndex::build_ranked(&sorted, Some(1)).unwrap();
        let (rows, rounds) = WORK.with(std::cell::Cell::get);
        let bound = (WINDOW / 64 / CHUNK + 2) as f64;
        assert!(
            rounds as f64 / rows as f64 <= bound,
            "{rounds} rounds over {rows} wide rows, more than {bound} a row"
        );
        assert_eq!(
            idx.to_bytes(),
            DoubleArrayIndex::build(&keys).unwrap().to_bytes()
        );
        for (i, k) in sorted.iter().enumerate() {
            assert_eq!(idx.id(k), Some(i as u64), "{k}");
        }
    }

    #[test]
    fn ids_are_byte_order_ranks_and_duplicates_collapse() {
        let idx = DoubleArrayIndex::build(["b", "a", "北", "a", ""]).unwrap();
        assert_eq!(idx.len(), 4);
        assert_eq!(
            ["", "a", "b", "北"].map(|k| idx.id(k)),
            [Some(0), Some(1), Some(2), Some(3)]
        );
    }

    #[test]
    fn round_trips_through_bytes_and_files() {
        let idx = DoubleArrayIndex::build(keys()).unwrap();
        let bytes = idx.to_bytes();
        assert_eq!(bytes.len(), idx.serialized_len());
        let back = DoubleArrayIndex::from_bytes(&bytes).unwrap();
        assert_eq!(back.to_bytes(), bytes);
        let path = std::env::temp_dir().join(format!("lexindex_da_{}.bda", std::process::id()));
        idx.save(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let loaded = DoubleArrayIndex::load(&path).unwrap();
        #[cfg(feature = "mmap")]
        // SAFETY: the file is this test's own and nothing writes it while the index lives.
        let mapped = unsafe { DoubleArrayIndex::load_mmap(&path) }.unwrap();
        for k in keys() {
            assert_eq!(loaded.id(&k), idx.id(&k));
            #[cfg(feature = "mmap")]
            assert_eq!(mapped.id(&k), idx.id(&k));
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn the_same_keys_always_produce_the_same_blob() {
        let a = DoubleArrayIndex::build(keys()).unwrap().to_bytes();
        let mut reversed = keys();
        reversed.reverse();
        assert_eq!(DoubleArrayIndex::build(reversed).unwrap().to_bytes(), a);
    }

    /// Every truncation and every flipped byte of a small blob, and a stride through a large one:
    /// `keys()` reach U+FFFF, so its code table alone is 128 KiB.
    #[test]
    fn from_bytes_never_panics_on_a_truncated_or_flipped_blob() {
        let small = DoubleArrayIndex::build(["", "a", "ab", "é", "éa", "b"])
            .unwrap()
            .to_bytes();
        let large = DoubleArrayIndex::build(keys()).unwrap().to_bytes();
        for (bytes, step) in [(&small, 1), (&large, 97)] {
            for len in (0..bytes.len()).step_by(step) {
                assert!(DoubleArrayIndex::from_bytes(&bytes[..len]).is_err());
            }
            for at in (0..bytes.len()).step_by(step) {
                let mut b = bytes.clone();
                b[at] ^= 0x40;
                assert!(
                    DoubleArrayIndex::from_bytes(&b).is_err(),
                    "flip at {at} loaded"
                );
            }
        }
    }

    /// Re-hash a tampered blob, so that only the structural checks stand between it and a query.
    fn rehash(b: &mut [u8]) {
        let payload = crate::blob::hash_block(&b[HEADER..]);
        b[40..48].copy_from_slice(&payload.to_le_bytes());
        let check = crate::blob::hash_bytes(&b[..CHECKED]) as u32;
        b[CHECKED..HEADER].copy_from_slice(&check.to_le_bytes());
    }

    /// The checks the walks rely on are structural, not the checksums: an attacker recomputes
    /// those. A slot naming a row past the array, an id past the end, a label past the largest —
    /// each refused with valid checksums.
    #[test]
    fn a_rehashed_blob_is_still_refused_where_a_walk_would_read_out_of_bounds() {
        let idx = DoubleArrayIndex::build(keys()).unwrap();
        let bytes = idx.to_bytes();
        let n_slots = u64_at(&bytes, 20) as usize;
        let slot_at = |b: &[u8], s: usize| u64_at(b, HEADER + 8 * s);
        let inner = (0..n_slots)
            .find(|&s| {
                let v = slot_at(&bytes, s);
                v & LABEL_MASK != 0 && v & LEAF == 0
            })
            .unwrap();
        let word = (0..n_slots)
            .find(|&s| slot_at(&bytes, s) & WORD != 0)
            .unwrap();
        let tamper = |s: usize, v: u64| {
            let mut b = bytes.clone();
            b[HEADER + 8 * s..HEADER + 8 * s + 8].copy_from_slice(&v.to_le_bytes());
            rehash(&mut b);
            b
        };
        let v = slot_at(&bytes, inner);
        let far = (v & !(BASE_MASK << BASE_SHIFT)) | ((n_slots as u64 - 1) << BASE_SHIFT);
        assert!(DoubleArrayIndex::from_bytes(&tamper(inner, far)).is_err());
        let v = slot_at(&bytes, word);
        let past = (v & ((1 << ID_SHIFT) - 1)) | ((idx.len() as u64) << ID_SHIFT);
        assert!(DoubleArrayIndex::from_bytes(&tamper(word, past)).is_err());
        // A code-table label past the largest.
        let mut b = bytes.clone();
        let table_at = HEADER + 8 * n_slots;
        b[table_at..table_at + 2].copy_from_slice(&u16::MAX.to_le_bytes());
        rehash(&mut b);
        assert!(DoubleArrayIndex::from_bytes(&b).is_err());
        // And the untouched blob, re-hashed, still loads.
        let mut b = bytes.clone();
        rehash(&mut b);
        assert!(DoubleArrayIndex::from_bytes(&b).is_ok());
    }

    /// The checks [`slots_malformed`] makes, one slot at a time and spelled out.
    fn slot_malformed(v: u64, n: u64, last_base: u64) -> bool {
        let (word, leaf) = (v & WORD != 0, v & LEAF != 0);
        let (base, id) = ((v >> BASE_SHIFT) & BASE_MASK, v >> ID_SHIFT);
        if v & LABEL_MASK == 0 {
            return v != 0;
        }
        !word && id != 0
            || leaf && (!word || base != 0)
            || !leaf && base > last_base
            || word && id >= n
    }

    /// One slot among well-formed ones, anywhere in the array: every field on either side of
    /// every bound the walk checks, and bits at random, whole or in either half.
    #[test]
    fn the_slot_walk_refuses_exactly_what_the_checks_spell() {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut random = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let bounds = [
            (0, 0, 1),
            (1, 0, 1),
            (2, 1, 3),
            (1000, 5000, 700),
            (
                MAX_KEYS as u64,
                (MAX_SLOTS - MAX_ALPHABET - 1) as u64,
                MAX_ALPHABET,
            ),
        ];
        for (n, last_base, max_label) in bounds {
            let n_slots = last_base as usize + max_label + 1;
            let near = |x: u64| [0, 1, x.saturating_sub(1), x, x + 1, 1 << 14, x & !0x3FFF];
            let mut cases = Vec::new();
            for label in [0, 1, LABEL_MASK] {
                for flags in 0..4 {
                    for base in near(last_base).into_iter().chain([BASE_MASK]) {
                        for id in near(n).into_iter().chain([MAX_KEYS as u64 - 1]) {
                            cases.push(
                                label
                                    | flags << 16
                                    | (base & BASE_MASK) << BASE_SHIFT
                                    | (id % MAX_KEYS as u64) << ID_SHIFT,
                            );
                        }
                    }
                }
            }
            for _ in 0..1000 {
                cases.extend([random(), random() << 32, random() >> 32]);
            }
            for v in cases {
                for (len, at) in [(1, 0), (5, 4), (8, 3), (9, 8), (33, 17)] {
                    let mut slots = vec![0u64; len];
                    slots[at] = v;
                    let bytes: Vec<u8> = slots.iter().flat_map(|s| s.to_le_bytes()).collect();
                    let want = slot_malformed(v, n, last_base);
                    // `slots_malformed` takes the AVX2 copy where the CPU has one.
                    for got in [
                        slots_malformed(&bytes, n, max_label, n_slots),
                        slots_malformed_with(&bytes, n, max_label, n_slots),
                    ] {
                        assert_eq!(
                            got, want,
                            "slot {v:#x} at {at} of {len}, n {n}, last base {last_base}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn more_characters_than_labels_is_refused() {
        let keys: Vec<String> = (0x4E00u32..)
            .filter_map(char::from_u32)
            .chain((0x20000u32..).filter_map(char::from_u32))
            .take(MAX_ALPHABET + 1)
            .map(String::from)
            .collect();
        let err = DoubleArrayIndex::build(&keys[..MAX_ALPHABET + 1]).unwrap_err();
        assert!(err.to_string().contains("65 535"));
    }
}
