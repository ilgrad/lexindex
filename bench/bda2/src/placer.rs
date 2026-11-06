//! The shipped double-array placer and its breadth-first trie, copied from `src/double_array.rs`
//! lines 131-595 at `17b9dbd` (5.0.0). The changes: `MAX_SLOTS` is 2^28 rather than 2^23 (BDA2
//! declares its widths), the error is [`TooManySlots`], the test-only work counters are gone, and
//! the items the prototype reads are `pub(crate)`. Placement is otherwise byte for byte the
//! shipped one, so a slot count here equals `local/da3sim`'s `shipped_slots` on the same keys.
#![allow(clippy::needless_range_loop)]

use std::collections::HashMap;

/// Bases address up to 2^28 slots: what a header-declared width allows at 10 M keys.
pub(crate) const MAX_SLOTS: usize = 1 << 28;

/// No key ends at this node.
pub(crate) const NO_WORD: u32 = u32::MAX;

/// The trie needs more than [`MAX_SLOTS`] slots.
#[derive(Debug)]
pub struct TooManySlots;

/// The slots in use, as bits, sized for the largest array a slot can address, so that no search
/// runs off the end; and a summary bit a word, set while the word has a free slot, so that a search
/// crosses the densely packed bottom of the array 64 words at a time.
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
pub(crate) struct Trie {
    pub(crate) label: Vec<u16>,
    pub(crate) word: Vec<u32>,
    pub(crate) first: Vec<u32>,
}

impl Trie {
    /// `keys[id]` as labels are `labels[starts[id] .. starts[id + 1]]`, the keys distinct and in
    /// byte order from `first_key` on, and none of them empty.
    ///
    /// Byte order puts the keys under a node in one run of ids, as label order would, but runs
    /// its children in code-point order: each node's are sorted by label before they are numbered.
    pub(crate) fn build(labels: &[u16], starts: &[usize], first_key: usize) -> Self {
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

    pub(crate) fn kids(&self, v: usize) -> std::ops::Range<usize> {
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
struct Floors {
    first: Vec<usize>,
    pair: HashMap<u32, usize>,
    all: HashMap<Box<[u16]>, usize>,
}

impl Floors {
    fn new(max_label: usize) -> Self {
        Self {
            // A first child's slot is at least its label: bases start at 0.
            first: (0..=max_label).collect(),
            pair: HashMap::new(),
            all: HashMap::new(),
        }
    }

    /// The floors for the first label, the first two and all of them, 0 where none is known.
    fn get(&self, labels: &[u16]) -> (usize, usize, usize) {
        let pair = match labels {
            [a, b, ..] => self.pair.get(&pair_key(*a, *b)).copied().unwrap_or(0),
            _ => 0,
        };
        let all = if labels.len() > 2 {
            self.all.get(labels).copied().unwrap_or(0)
        } else {
            0
        };
        (self.first[usize::from(labels[0])], pair, all)
    }

    fn set_pair(&mut self, labels: &[u16], slot: usize) {
        self.pair.insert(pair_key(labels[0], labels[1]), slot);
    }

    fn set_all(&mut self, labels: &[u16], slot: usize) {
        match self.all.get_mut(labels) {
            Some(f) => *f = slot,
            None => {
                self.all.insert(labels.into(), slot);
            }
        }
    }
}

fn pair_key(a: u16, b: u16) -> u32 {
    u32::from(a) << 16 | u32::from(b)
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

/// The slot of the lowest set bit of `fit`, whose word 0 is word `w0` of the array.
#[inline(always)]
fn lowest(fit: &[u64; CHUNK], w0: usize) -> Option<usize> {
    let j = fit.iter().position(|&f| f != 0)?;
    Some(64 * (w0 + j) + fit[j].trailing_zeros() as usize)
}

/// Every row's base: the root's is 0, and every other row takes the lowest base no row has
/// whose slots are all free — at or above the [`WINDOW`]'s start while it applies — the rows with
/// the most children first. Wide rows are the hard ones to fit, so they go while the array is
/// sparse; the single-child rows, most of a lexicon's, then fill the holes from the bottom.
///
/// A search starts at the highest of its [`Floors`], walks the free slots its first child could
/// take, `CHUNK` words of 64 at a time, and tests the bases they imply against the other children's
/// slots, 64 bases a word at once.
pub(crate) fn place(t: &Trie, max_label: usize) -> Result<Vec<u32>, TooManySlots> {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2.
        return unsafe { place_avx2(t, max_label) };
    }
    place_with(t, max_label)
}

/// [`place`], its chunk tests four words an instruction rather than two.
///
/// # Safety
/// The CPU must have AVX2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn place_avx2(t: &Trie, max_label: usize) -> Result<Vec<u32>, TooManySlots> {
    place_with(t, max_label)
}

/// Inlined into each entry point, so that each compiles it for its own instruction set.
#[inline(always)]
fn place_with(t: &Trie, max_label: usize) -> Result<Vec<u32>, TooManySlots> {
    let too_many = || TooManySlots;
    let nodes = t.label.len();
    let mut base = vec![0u32; nodes];
    let mut o = Occupancy::new(max_label);
    o.take(0);
    o.take_base(0);
    for k in t.kids(0) {
        o.take(usize::from(t.label[k]));
    }
    let mut rows: Vec<u32> = (1..nodes as u32)
        .filter(|&v| !t.kids(v as usize).is_empty())
        .collect();
    rows.sort_by_key(|&v| std::cmp::Reverse(t.kids(v as usize).len()));
    // Every slot below `lo` is in use.
    let mut lo = 0usize;
    let mut floors = Floors::new(max_label);
    // Past this word a base would not fit a slot.
    let last_word = (MAX_SLOTS - max_label) / 64;
    // The other children's slots relative to the first child's: a word offset and a shift.
    let mut rel: Vec<(usize, u32)> = Vec::new();
    // The highest slot taken, the slots taken, and the single-child rows still to place.
    let mut top = 0usize;
    let mut used = 1 + t.kids(0).len();
    let mut singles = rows
        .iter()
        .filter(|&&v| t.kids(v as usize).len() == 1)
        .count();
    let span = WINDOW.max(4 * max_label);
    for v in rows {
        let labels = &t.label[t.kids(v as usize)];
        let c0 = usize::from(labels[0]);
        rel.clear();
        rel.extend(labels[1..].iter().map(|&c| {
            let r = usize::from(c) - c0;
            (r / 64, (r % 64) as u32)
        }));
        let w = o.open_from(lo / 64);
        lo = 64 * w + (!o.used[w]).trailing_zeros() as usize;
        // The first child's slot: every base is at least 0, every slot below `lo` is used, and
        // every floor holds. A floor is learned only by a search that started at or below it, and
        // a longer set's floor can lie above a shorter one's.
        let (f1, f2, fall) = floors.get(labels);
        let e1 = lo.max(f1);
        let e2 = e1.max(f2);
        let wide = labels.len() > 1;
        let reach = if wide { top.saturating_sub(span) } else { 0 };
        let free = (top + 1).saturating_sub(used);
        let from = if 2 * free < singles { reach } else { 0 };
        let mut e = e2.max(fall).max(from);
        let (mut learn1, mut learn2) = (e == e1, e == e2.max(from) && wide);
        let start = e;
        let s = 'search: loop {
            if wide && e < reach && e - start > 64 * SEARCH_CAP {
                e = reach;
                (learn1, learn2) = (false, false);
            }
            let w0 = o.open_from(e / 64);
            if w0 > last_word {
                return Err(too_many());
            }
            let mask0 = if w0 == e / 64 {
                u64::MAX << (e % 64)
            } else {
                u64::MAX
            };
            let open = o.open_words(w0);
            if rel.is_empty() || open.count_ones() <= SPARSE {
                let mut m = open;
                while m != 0 {
                    let j = m.trailing_zeros() as usize;
                    m &= m - 1;
                    let w = w0 + j;
                    let mut f = o.candidates(w, c0);
                    if j == 0 {
                        f &= mask0;
                    }
                    if f == 0 {
                        continue;
                    }
                    if learn1 {
                        floors.first[c0] = 64 * w + f.trailing_zeros() as usize;
                        learn1 = false;
                    }
                    for (r, &(dq, sh)) in rel.iter().enumerate() {
                        f &= !window(&o.used, w + dq, sh);
                        if f == 0 {
                            break;
                        }
                        if r == 0 && learn2 {
                            floors.set_pair(labels, 64 * w + f.trailing_zeros() as usize);
                            learn2 = false;
                        }
                    }
                    if f != 0 {
                        break 'search 64 * w + f.trailing_zeros() as usize;
                    }
                }
            } else {
                // Bit `i` of `fit[j]` stands for the base whose first child is slot
                // `64 (w0 + j) + i`.
                let mut fit = o.candidates_chunk(w0, c0);
                fit[0] &= mask0;
                if learn1 {
                    if let Some(s) = lowest(&fit, w0) {
                        floors.first[c0] = s;
                        learn1 = false;
                    }
                }
                for (r, &(dq, sh)) in rel.iter().enumerate() {
                    let from: &[u64; CHUNK + 1] = o.used[w0 + dq..w0 + dq + CHUNK + 1]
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
                    if r == 0 && learn2 {
                        floors.set_pair(labels, lowest(&fit, w0).expect("a bit is set"));
                        learn2 = false;
                    }
                }
                if let Some(s) = lowest(&fit, w0) {
                    break 'search s;
                }
            }
            e = 64 * (w0 + CHUNK);
        };
        if labels.len() > 2 {
            floors.set_all(labels, s);
        }
        // No fit lies below `e`, which is at least `c0`.
        let b = s - c0;
        if b + max_label >= MAX_SLOTS {
            return Err(too_many());
        }
        o.take_base(b);
        for &c in labels {
            o.take(b + usize::from(c));
        }
        top = top.max(b + usize::from(labels[labels.len() - 1]));
        used += labels.len();
        singles -= usize::from(!wide);
        base[v as usize] = b as u32;
    }
    Ok(base)
}
