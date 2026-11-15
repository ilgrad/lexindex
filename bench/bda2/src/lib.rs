//! `BDA2`, the deciding prototype (DA-1 + DA-2 + DA-4 of `plans/2026-11-03-be-the-best.md`, the
//! header `plans/2026-11-03-da3-sim.md` recommends): a character-wise double array over the
//! **minimal-prefix** trie, placed by the shipped placer, with
//!
//! - header-declared field widths (`label`, `base`, `id`, `offset` bits from the build);
//! - a **label-free leaf**: bases are unique, so the slot at `base + x` belongs to one row, and a
//!   leaf's suffix stored *from its edge character on* makes the suffix compare the label check;
//! - the suffix's length in the leaf, so a probe of another length is refused with no tail load;
//! - suffixes of up to `inline_max` (≤ 4) bytes inside the leaf, the rest in a **suffix-merged**
//!   tail (sorted by reversed bytes, a suffix that ends the next one points into it); a suffix past
//!   254 bytes is `[u32 len][bytes]`, unmerged;
//! - `S`-byte slots, `S` ∈ {7, 8}, read as one unaligned 8-byte load.
//!
//! Ids are ranks in byte order, as `DoubleArrayIndex` gives `StringIndex`'s ids. Not the shipped
//! format: no serialisation, no loader, no walks other than `id`. Everything the `unsafe` reads rely
//! on is established by `build` and re-checked by [`Bda2::validate`] before `build` returns.
//!
//! Slot layouts, bit 0 first (`L`, `B`, `I`, `O` the declared widths):
//!
//! ```text
//! inner  0 | label L | WORD | base B | id I
//! leaf   1 | INLINE=0 | id I | len 8 | offset O          (len 255: the tail holds [u32 len][bytes])
//! leaf   1 | INLINE=1 | id I | len-1 2 | bytes 32
//! ```
//!
//! Bit 0 and the label sit together, so one masked compare tests "an inner slot of this label".
//!
//! **Fused unary edges** (DA-F, `F = true`, [`Bda2::build_fused`]): a non-WORD inner slot leaves its
//! id field idle, so a chain of single-child, non-WORD inner nodes below it folds into it. The
//! slot is still addressed by the chain's first label; its id field holds up to `fuse_max`
//! following labels, low first and ended by a zero (no label is zero), which the step compares a
//! character at a time; its base is the chain's last node's. The FUSED bit sits inside the check
//! mask, so a fused slot fails an unfused step's compare and is read on that compare's cold side:
//! a step that meets no fused slot runs the same instructions as without DA-F.
//!
//! `F = 1` stores the chain as labels; `F = 2` as its UTF-8 bytes, up to 4, compared at once as
//! an inline leaf's are (no table read, no character loop):
//!
//! ```text
//! inner  0 | label L | WORD | FUSED=0 | base B | id I     (FUSED only when built with `F > 0`)
//! F = 1  0 | label L | 0    | 1       | base B | label L × up to fuse_max, then 0
//! F = 2  0 | label L | 0    | 1       | base B | len-1 2 | bytes 8 × len, len ≤ fuse_max ≤ 4
//! ```
mod pages;
mod placer;
pub mod sim;

pub use pages::{HUGE, HugeBytes};
pub use placer::TooManySlots;

use placer::{NO_WORD, Trie};

/// The code table covers the Basic Multilingual Plane; the characters past it are looked up.
const BMP: u32 = 0x1_0000;
/// A suffix this long or longer is escaped: `[u32 len][bytes]` at its offset, unmerged.
const ESCAPE: usize = 255;
const NONE: u32 = u32::MAX;
/// Bytes a shipped header would take: magic, counts, the four widths, `slot_bytes`, `inline_max`.
pub const HEADER: usize = 64;

#[derive(Debug)]
pub enum BuildError {
    /// Keys must be strictly ascending in byte order.
    NotSorted,
    TooManySlots,
    /// A slot layout needs more bits than `S` bytes hold.
    Widths(String),
    /// More distinct characters than a 16-bit label numbers.
    Alphabet,
}

impl From<TooManySlots> for BuildError {
    fn from(_: TooManySlots) -> Self {
        BuildError::TooManySlots
    }
}

/// The declared widths, in bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Widths {
    pub label: u32,
    pub base: u32,
    pub id: u32,
    pub offset: u32,
}

impl Widths {
    pub fn inner_bits(&self) -> u32 {
        2 + self.label + self.base + self.id
    }
    pub fn tail_leaf_bits(&self) -> u32 {
        10 + self.id + self.offset
    }
    pub fn inline_leaf_bits(&self) -> u32 {
        36 + self.id
    }
}

/// What a build produced, for the report.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub keys: usize,
    pub nodes: usize,
    pub slots: usize,
    pub max_label: usize,
    pub table_len: usize,
    pub supp: usize,
    pub leaves: usize,
    pub inline_leaves: usize,
    pub tail_leaves: usize,
    pub escaped: usize,
    pub prefix_keys: usize,
    /// Suffix bytes of the tail leaves before merging, and the tail as stored.
    pub tail_raw: usize,
    pub tail_bytes: usize,
}

/// Observes the loads a lookup issues; the no-op one compiles away.
pub trait Trace {
    /// The code-table entry of `cp`: its address comes from the key, not the chain.
    fn table(&mut self, cp: u32);
    /// Slot `s`: the chain's one dependent load a character.
    fn slot(&mut self, s: usize);
    /// `len` tail bytes from offset `off`, after the leaf slot that names them.
    fn tail(&mut self, off: usize, len: usize);
}

pub struct NoTrace;

impl Trace for NoTrace {
    #[inline(always)]
    fn table(&mut self, _: u32) {}
    #[inline(always)]
    fn slot(&mut self, _: usize) {}
    #[inline(always)]
    fn tail(&mut self, _: usize, _: usize) {}
}

/// The prototype with `S`-byte slots; `F` compiles in the fused-edge step.
pub struct Bda2<const S: usize, const F: u8 = 0> {
    /// `[slots, S each, 8 bytes of padding, to 64][code table, 2 B each, to 64][tail, 8 padding]`.
    blob: HugeBytes,
    n_slots: usize,
    table_at: usize,
    table_len: usize,
    tail_at: usize,
    tail_len: usize,
    /// `(code point, label)` past the BMP, ascending.
    supp: Box<[(u32, u16)]>,
    empty: Option<u32>,
    widths: Widths,
    // Derived from `widths`.
    check_mask: u64,
    word_bit: u64,
    base_shift: u32,
    base_mask: u64,
    inner_id_shift: u32,
    id_mask: u64,
    len_shift: u32,
    off_shift: u32,
    off_mask: u64,
    inline_shift: u32,
    // DA-F: the FUSED bit (0 without `F`), and a label's mask.
    fused_bit: u64,
    label_mask: u64,
    pub stats: Stats,
}

fn bits(max_value: usize) -> u32 {
    (usize::BITS - max_value.leading_zeros()).max(1)
}

fn mask(width: u32) -> u64 {
    if width >= 64 {
        u64::MAX
    } else {
        (1u64 << width) - 1
    }
}

fn lcp(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// The start of the character holding byte `at`.
fn floor_char(key: &[u8], mut at: usize) -> usize {
    while at > 0 && at < key.len() && (key[at] & 0xC0) == 0x80 {
        at -= 1;
    }
    at
}

fn char_len(lead: u8) -> usize {
    match lead {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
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

/// `n` bytes at `t` against `r`, `n == r.len() >= 1`, in words: no call into libc, and no read
/// outside either range.
///
/// # Safety
/// `t` must be readable for `r.len()` bytes.
#[inline(always)]
unsafe fn eq_bytes(t: *const u8, r: &[u8]) -> bool {
    let n = r.len();
    let p = r.as_ptr();
    // SAFETY: every read below is inside `[0, n)` of both ranges.
    unsafe {
        let ld8 = |q: *const u8, k: usize| q.add(k).cast::<u64>().read_unaligned();
        let ld4 = |q: *const u8, k: usize| q.add(k).cast::<u32>().read_unaligned();
        if n >= 8 {
            let mut k = 0;
            while k + 8 < n {
                if ld8(t, k) != ld8(p, k) {
                    return false;
                }
                k += 8;
            }
            ld8(t, n - 8) == ld8(p, n - 8)
        } else if n >= 4 {
            ld4(t, 0) == ld4(p, 0) && ld4(t, n - 4) == ld4(p, n - 4)
        } else {
            let mut k = 0;
            while k < n {
                if *t.add(k) != *p.add(k) {
                    return false;
                }
                k += 1;
            }
            true
        }
    }
}

/// The suffixes of `idx` (each `tail(i)`, at most 254 bytes), suffix-merged into `buf`: sorted by
/// their reversed bytes, a suffix that ends the next one points into it (`local/da3sim`'s
/// `merge`). Returns each one's offset into `buf`, by the position in `idx`.
fn merge_tails<'a>(
    idx: &mut [u32],
    tail: impl Fn(u32) -> &'a [u8],
    buf: &mut Vec<u8>,
) -> Vec<(u32, u32)> {
    idx.sort_unstable_by(|&a, &b| tail(a).iter().rev().cmp(tail(b).iter().rev()));
    let mut out = Vec::with_capacity(idx.len());
    let mut chain_end = 0usize;
    for j in (0..idx.len()).rev() {
        let t = tail(idx[j]);
        let shared = j + 1 < idx.len() && tail(idx[j + 1]).ends_with(t);
        if !shared {
            buf.extend_from_slice(t);
            chain_end = buf.len();
        }
        out.push((idx[j], (chain_end - t.len()) as u32));
    }
    out
}

/// DA-F: `t` with every chain of single-child, non-WORD inner nodes under a non-WORD head folded
/// into the head: up to `k` labels of `l` bits each, or, given each label's UTF-8 as `utf8[label]`,
/// up to `k` bytes. Returns the new trie (breadth-first, as `Trie::build` numbers it) and each new
/// node's count (labels or bytes) and packed chain; a new node's children are the children of its
/// chain's last node.
fn fuse(t: &Trie, k: usize, l: u32, utf8: Option<&[(u32, usize)]>) -> (Trie, Vec<u8>, Vec<u64>) {
    let mut nt = Trie {
        label: vec![0],
        word: vec![NO_WORD],
        first: Vec::new(),
    };
    let (mut end, mut count, mut packed) = (vec![0u32], vec![0u8], vec![0u64]);
    let mut v = 0;
    while v < nt.label.len() {
        nt.first.push(nt.label.len() as u32);
        for c in t.kids(end[v] as usize) {
            let (mut e, mut m, mut lab) = (c, 0usize, 0u64);
            while m < k && t.word[e] == NO_WORD && t.kids(e).len() == 1 {
                let d = t.kids(e).start;
                if t.kids(d).is_empty() || t.word[d] != NO_WORD {
                    break;
                }
                match utf8 {
                    None => {
                        lab |= u64::from(t.label[d]) << (m as u32 * l);
                        m += 1;
                    }
                    Some(u) => {
                        let (bytes, w) = u[usize::from(t.label[d])];
                        if m + w > k {
                            break;
                        }
                        lab |= u64::from(bytes) << (8 * m);
                        m += w;
                    }
                }
                e = d;
            }
            nt.label.push(t.label[c]);
            nt.word.push(t.word[c]);
            end.push(e as u32);
            count.push(m as u8);
            packed.push(lab);
        }
        v += 1;
    }
    nt.first.push(nt.label.len() as u32);
    (nt, count, packed)
}

impl<const S: usize, const F: u8> Bda2<S, F> {
    const SLOT_MASK: u64 = if S >= 8 {
        u64::MAX
    } else {
        (1u64 << (8 * S)) - 1
    };

    /// `keys` strictly ascending in byte order; a key's id is its position. `inline_max` ≤ 4.
    pub fn build<K: AsRef<str>>(keys: &[K], inline_max: usize) -> Result<Self, BuildError> {
        Self::build_fused(keys, inline_max, 0)
    }

    /// [`build`](Self::build) with chains of up to `fuse_max` single-child nodes folded into one
    /// slot (DA-F); needs `F`.
    pub fn build_fused<K: AsRef<str>>(
        keys: &[K],
        inline_max: usize,
        fuse_max: usize,
    ) -> Result<Self, BuildError> {
        assert!(F != 0 || fuse_max == 0, "fused slots need the fused step");
        assert!(F != 2 || fuse_max <= 4, "a byte chain is 4 bytes at most");
        assert!(S == 7 || S == 8, "slots are 7 or 8 bytes");
        assert!(inline_max <= 4, "a leaf holds at most 4 suffix bytes");
        let n = keys.len();
        if !keys.windows(2).all(|w| w[0].as_ref() < w[1].as_ref()) {
            return Err(BuildError::NotSorted);
        }
        let key = |i: usize| keys[i].as_ref().as_bytes();
        let empty = (n > 0 && key(0).is_empty()).then_some(0u32);
        let first = usize::from(empty.is_some());

        // Each key's minimal prefix: through the character that tells it from both neighbours,
        // or the whole key when it is a prefix of the next. `edge` is the byte its last character
        // starts at, for a key whose prefix ends at a leaf.
        let mut edge = vec![NONE; n];
        let mut mp_end = vec![0u32; n];
        let mut prefix_keys = 0;
        for i in first..n {
            let k = key(i);
            let before = if i > first { lcp(k, key(i - 1)) } else { 0 };
            let after = if i + 1 < n { lcp(k, key(i + 1)) } else { 0 };
            let shared = before.max(after);
            if shared == k.len() {
                prefix_keys += 1;
                mp_end[i] = k.len() as u32;
            } else {
                let e = floor_char(k, shared);
                edge[i] = e as u32;
                mp_end[i] = (e + char_len(k[e])) as u32;
            }
        }

        // Labels by frequency over the characters the slots hold, ties by code point.
        let mut freq: Vec<u64> = Vec::new();
        for i in first..n {
            let k = keys[i].as_ref();
            for c in k[..mp_end[i] as usize].chars() {
                let cp = c as usize;
                if cp >= freq.len() {
                    freq.resize(cp + 1, 0);
                }
                freq[cp] += 1;
            }
        }
        let mut alphabet: Vec<(u64, u32)> = freq
            .iter()
            .enumerate()
            .filter(|&(_, &f)| f > 0)
            .map(|(cp, &f)| (f, cp as u32))
            .collect();
        drop(freq);
        if alphabet.len() >= u16::MAX as usize {
            return Err(BuildError::Alphabet);
        }
        alphabet.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let max_label = alphabet.len();
        let table_len = alphabet
            .iter()
            .map(|&(_, cp)| cp)
            .filter(|&cp| cp < BMP)
            .max()
            .map_or(0, |cp| cp as usize + 1);
        let mut table = vec![0u16; table_len];
        let mut supp: Vec<(u32, u16)> = Vec::new();
        for (rank, &(_, cp)) in alphabet.iter().enumerate() {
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
        let mut labels: Vec<u16> = Vec::new();
        let mut starts: Vec<usize> = Vec::with_capacity(n + 1);
        for i in 0..n {
            starts.push(labels.len());
            if i >= first {
                let k = keys[i].as_ref();
                labels.extend(k[..mp_end[i] as usize].chars().map(|c| label_of(c as u32)));
            }
        }
        starts.push(labels.len());
        drop(mp_end);
        let trie = Trie::build(&labels, &starts, first);
        drop((labels, starts));
        let label_bits = bits(max_label);
        let (trie, fused_count, fused_labels) = if fuse_max > 0 {
            let utf8: Vec<(u32, usize)> = std::iter::once((0, 0))
                .chain(alphabet.iter().map(|&(_, cp)| {
                    let mut buf = [0u8; 4];
                    let w = char::from_u32(cp)
                        .expect("a character")
                        .encode_utf8(&mut buf)
                        .len();
                    (u32::from_le_bytes(buf), w)
                }))
                .collect();
            fuse(&trie, fuse_max, label_bits, (F == 2).then_some(&utf8[..]))
        } else {
            let nodes = trie.label.len();
            (trie, vec![0u8; nodes], vec![0u64; nodes])
        };
        let max_fused = fused_count.iter().copied().max().unwrap_or(0) as u32;
        let nodes = trie.label.len();
        let base = if max_label == 0 {
            vec![0; nodes]
        } else {
            placer::place(&trie, max_label)?
        };
        let top = base.iter().copied().max().unwrap_or(0) as usize;
        let n_slots = if max_label == 0 {
            0
        } else {
            top + max_label + 1
        };

        // The leaves' suffixes, from the edge character on: inline, merged, or escaped.
        let tail_of = |id: u32| -> &[u8] { &key(id as usize)[edge[id as usize] as usize..] };
        let mut mergeable: Vec<u32> = Vec::new();
        let mut escaped: Vec<u32> = Vec::new();
        let (mut leaves, mut inline_leaves, mut tail_raw) = (0usize, 0usize, 0usize);
        for k in 0..nodes {
            if k == 0 || !trie.kids(k).is_empty() {
                continue;
            }
            let id = trie.word[k];
            debug_assert_ne!(id, NO_WORD, "a leaf is a key");
            debug_assert_ne!(edge[id as usize], NONE, "a leaf key has an edge");
            leaves += 1;
            let len = tail_of(id).len();
            if len <= inline_max {
                inline_leaves += 1;
            } else if len < ESCAPE {
                tail_raw += len;
                mergeable.push(id);
            } else {
                tail_raw += len;
                escaped.push(id);
            }
        }
        let mut tail: Vec<u8> = Vec::new();
        let mut offset = vec![NONE; n];
        for (id, off) in merge_tails(&mut mergeable, tail_of, &mut tail) {
            offset[id as usize] = off;
        }
        for &id in &escaped {
            offset[id as usize] = tail.len() as u32;
            let t = tail_of(id);
            tail.extend_from_slice(&(t.len() as u32).to_le_bytes());
            tail.extend_from_slice(t);
        }
        let max_off = offset
            .iter()
            .copied()
            .filter(|&o| o != NONE)
            .max()
            .unwrap_or(0) as usize;
        let widths = Widths {
            label: bits(max_label),
            base: bits(top),
            id: bits(n.saturating_sub(1)),
            offset: bits(max_off),
        };
        let room = 8 * S as u32;
        let mut need = vec![("inner", widths.inner_bits())];
        if !mergeable.is_empty() || !escaped.is_empty() {
            need.push(("tail leaf", widths.tail_leaf_bits()));
        }
        if inline_leaves > 0 {
            need.push(("inline leaf", widths.inline_leaf_bits()));
        }
        let fl = u32::from(fuse_max > 0);
        if fl == 1 {
            need.push(("inner with FUSED", widths.inner_bits() + 1));
            let chain = if F == 2 {
                2 + 8 * max_fused
            } else {
                max_fused * widths.label
            };
            need.push(("fused inner", 3 + widths.label + widths.base + chain));
        }
        if let Some((what, b)) = need.iter().find(|&&(_, b)| b > room) {
            return Err(BuildError::Widths(format!(
                "{what} slot needs {b} bits, {S}-byte slots hold {room} ({widths:?})"
            )));
        }

        let slots_len = (S * n_slots + 8).next_multiple_of(64);
        let table_at = slots_len;
        let tail_at = table_at + (2 * table_len).next_multiple_of(64);
        let tail_len = tail.len();
        let mut blob = HugeBytes::zeroed(tail_at + tail_len + 8);
        let l = widths.label;
        let fused_bit = u64::from(fl) << (2 + l);
        let base_shift = 2 + l + fl;
        let inner_id_shift = base_shift + widths.base;
        let len_shift = 2 + widths.id;
        let off_shift = len_shift + 8;
        let inline_shift = len_shift + 2;
        {
            let put = |blob: &mut HugeBytes, s: usize, v: u64| {
                let at = S * s;
                let old = u64::from_le_bytes(blob[at..at + 8].try_into().expect("8 bytes"));
                debug_assert_eq!(old & Self::SLOT_MASK, 0, "slot {s} written twice");
                let v = v | (old & !Self::SLOT_MASK);
                blob[at..at + 8].copy_from_slice(&v.to_le_bytes());
            };
            for v in 0..nodes {
                let b = base[v] as usize;
                for k in trie.kids(v) {
                    let c = u64::from(trie.label[k]);
                    let w = trie.word[k];
                    let s = if !trie.kids(k).is_empty() {
                        let mut s = c << 1 | u64::from(base[k]) << base_shift;
                        if w != NO_WORD {
                            s |= 1 << (1 + l) | u64::from(w) << inner_id_shift;
                        } else if fused_count[k] > 0 && F == 2 {
                            s |= fused_bit
                                | u64::from(fused_count[k] - 1) << inner_id_shift
                                | fused_labels[k] << (inner_id_shift + 2);
                        } else if fused_count[k] > 0 {
                            s |= fused_bit | fused_labels[k] << inner_id_shift;
                        }
                        s
                    } else {
                        let t = tail_of(w);
                        let mut s = 1 | u64::from(w) << 2;
                        if t.len() <= inline_max {
                            let mut bytes = [0u8; 4];
                            bytes[..t.len()].copy_from_slice(t);
                            s |= 2
                                | ((t.len() - 1) as u64) << len_shift
                                | u64::from(u32::from_le_bytes(bytes)) << inline_shift;
                        } else {
                            let len = t.len().min(ESCAPE) as u64;
                            s |= len << len_shift | u64::from(offset[w as usize]) << off_shift;
                        }
                        s
                    };
                    put(&mut blob, b + usize::from(trie.label[k]), s);
                }
            }
        }
        for (cp, &lab) in table.iter().enumerate() {
            blob[table_at + 2 * cp..table_at + 2 * cp + 2].copy_from_slice(&lab.to_le_bytes());
        }
        blob[tail_at..tail_at + tail_len].copy_from_slice(&tail);

        let stats = Stats {
            keys: n,
            nodes,
            slots: n_slots,
            max_label,
            table_len,
            supp: supp.len(),
            leaves,
            inline_leaves,
            tail_leaves: mergeable.len() + escaped.len(),
            escaped: escaped.len(),
            prefix_keys,
            tail_raw,
            tail_bytes: tail_len,
        };
        let me = Self {
            blob,
            n_slots,
            table_at,
            table_len,
            tail_at,
            tail_len,
            supp: supp.into_boxed_slice(),
            empty,
            widths,
            check_mask: mask(1 + l) | fused_bit,
            word_bit: 1 << (1 + l),
            base_shift,
            base_mask: mask(widths.base),
            inner_id_shift,
            id_mask: mask(widths.id),
            len_shift,
            off_shift,
            off_mask: mask(widths.offset),
            inline_shift,
            fused_bit,
            label_mask: mask(l),
            stats,
        };
        me.validate().map_err(BuildError::Widths)?;
        Ok(me)
    }

    /// What every `unsafe` read in [`id`](Self::id) relies on, checked over every slot: an inner
    /// slot's row fits the array, a leaf's suffix fits the tail, an id is below `n`. A loader of the
    /// shipped format would run the same walk.
    pub fn validate(&self) -> Result<(), String> {
        let n = self.stats.keys as u64;
        let max_label = self.stats.max_label;
        for s in 0..self.n_slots {
            // SAFETY: `s < n_slots`.
            let v = unsafe { self.slot(s) };
            if v == 0 {
                continue;
            }
            if v & 1 == 0 {
                let label = (v >> 1) & mask(self.widths.label);
                let base = ((v >> self.base_shift) & self.base_mask) as usize;
                if label == 0 || label as usize > max_label || base + max_label >= self.n_slots {
                    return Err(format!("inner slot {s} is out of range: {v:#x}"));
                }
                if v & self.word_bit != 0 && (v >> self.inner_id_shift) & self.id_mask >= n {
                    return Err(format!("inner slot {s} has an id past n"));
                }
                if v & self.fused_bit != 0 && F == 2 {
                    let len = ((v >> self.inner_id_shift) & 3) as usize + 1;
                    let bytes = (v >> (self.inner_id_shift + 2)).to_le_bytes();
                    // A matching probe moves past these bytes: they must end on a character.
                    if v & self.word_bit != 0
                        || bytes[len..].iter().any(|&y| y != 0)
                        || std::str::from_utf8(&bytes[..len]).is_err()
                    {
                        return Err(format!("fused slot {s} is not WORD-free, whole UTF-8"));
                    }
                } else if v & self.fused_bit != 0 {
                    let mut f = v >> self.inner_id_shift;
                    let ok = v & self.word_bit == 0 && f != 0;
                    while f & self.label_mask != 0 {
                        if (f & self.label_mask) as usize > max_label {
                            return Err(format!("fused slot {s} has a label out of range"));
                        }
                        f >>= self.widths.label;
                    }
                    if !ok || f != 0 {
                        return Err(format!(
                            "fused slot {s} is not WORD-free, zero-ended labels"
                        ));
                    }
                }
            } else {
                if (v >> 2) & self.id_mask >= n {
                    return Err(format!("leaf slot {s} has an id past n"));
                }
                if v & 2 == 0 {
                    let (off, len) = self.tail_span(v);
                    if off + len > self.tail_len || len == 0 {
                        return Err(format!("leaf slot {s} names bytes past the tail"));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn widths(&self) -> Widths {
        self.widths
    }

    pub fn len(&self) -> usize {
        self.stats.keys
    }

    pub fn is_empty(&self) -> bool {
        self.stats.keys == 0
    }

    /// The bytes a shipped blob would hold: a header, the slots, the code table, the
    /// supplementary characters (8 B each), the tail.
    pub fn bytes(&self) -> usize {
        HEADER + S * self.n_slots + 2 * self.table_len + 8 * self.supp.len() + self.tail_len
    }

    /// Bytes of the in-memory buffer (padding included), and how much of it the kernel put on
    /// huge pages.
    pub fn buffer(&self) -> (usize, Option<u64>) {
        (self.blob.len(), self.blob.huge_kib())
    }

    /// Byte offsets of the regions inside the buffer, for the cache simulation.
    pub fn regions(&self) -> (usize, usize, usize) {
        (0, self.table_at, self.tail_at)
    }

    /// Slot `s`.
    ///
    /// # Safety
    /// `s < n_slots`.
    #[inline(always)]
    unsafe fn slot(&self, s: usize) -> u64 {
        debug_assert!(s < self.n_slots, "slot {s} of {}", self.n_slots);
        // SAFETY: the slots region is `S * n_slots + 8` bytes or more, so eight bytes from `S * s`
        // are inside it.
        let v = unsafe { self.blob.as_ptr().add(S * s).cast::<u64>().read_unaligned() };
        u64::from_le(v) & Self::SLOT_MASK
    }

    /// A tail leaf's suffix as `(offset into the tail, bytes)`, past an escape's length word.
    #[inline(always)]
    fn tail_span(&self, v: u64) -> (usize, usize) {
        let off = ((v >> self.off_shift) & self.off_mask) as usize;
        let len = ((v >> self.len_shift) & 0xFF) as usize;
        if len < ESCAPE {
            return (off, len);
        }
        let at = self.tail_at + off;
        let word = u32::from_le_bytes(self.blob[at..at + 4].try_into().expect("4 bytes"));
        (off + 4, word as usize)
    }

    #[inline(always)]
    fn label(&self, cp: u32) -> u64 {
        if (cp as usize) < self.table_len {
            // SAFETY: entry `cp` of the table is inside the buffer.
            u64::from(u16::from_le(unsafe {
                self.blob
                    .as_ptr()
                    .add(self.table_at + 2 * cp as usize)
                    .cast::<u16>()
                    .read_unaligned()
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

    /// Id of `key` — its rank among the keys — or `None` if absent.
    #[inline(always)]
    pub fn id(&self, key: &str) -> Option<u32> {
        self.walk(key, &mut NoTrace)
    }

    /// [`id`](Self::id), reporting every load to `t`.
    #[inline(always)]
    pub fn walk<T: Trace>(&self, key: &str, t: &mut T) -> Option<u32> {
        let b = key.as_bytes();
        if b.is_empty() {
            return self.empty;
        }
        let mut base = 0usize;
        let mut i = 0;
        loop {
            // SAFETY: `key` is UTF-8 and `i` a character boundary inside it.
            let (cp, w) = unsafe { decode(b, i) };
            let x = self.label(cp);
            if (cp as usize) < self.table_len {
                t.table(cp);
            }
            if x == 0 {
                return None;
            }
            t.slot(base + x as usize);
            // SAFETY: `base` is a row's, and `validate` held every row's `max_label` slots past
            // its base inside the array; `x <= max_label`.
            let v = unsafe { self.slot(base + x as usize) };
            if v & self.check_mask != x << 1 {
                // An empty slot, another row's inner slot, or a leaf: a leaf of another row
                // fails the compare at its first character, whose label is not `x`.
                if v & 1 == 0 {
                    if F == 2 && v & self.check_mask == x << 1 | self.fused_bit {
                        // A chain's nodes have one child each and hold no key: other bytes, or a
                        // probe that ends inside the chain or at its end, is absent.
                        i += w;
                        let len = ((v >> self.inner_id_shift) & 3) as usize + 1;
                        let rest = &b[i..];
                        if rest.len() <= len {
                            return None;
                        }
                        let want = (v >> (self.inner_id_shift + 2)) as u32;
                        let got = if len == 1 {
                            u32::from(rest[0])
                        } else {
                            let lo = u16::from_le_bytes([rest[0], rest[1]]);
                            let hi = u16::from_le_bytes([rest[len - 2], rest[len - 1]]);
                            u32::from(lo) | u32::from(hi) << (8 * (len - 2))
                        };
                        if got != want {
                            return None;
                        }
                        i += len;
                        base = ((v >> self.base_shift) & self.base_mask) as usize;
                        continue;
                    }
                    if F == 1 && v & self.check_mask == x << 1 | self.fused_bit {
                        // A chain's nodes have one child each and hold no key: another
                        // character, or a probe that ends inside the chain or at its end, is
                        // absent.
                        i += w;
                        let mut f = v >> self.inner_id_shift;
                        loop {
                            if i == b.len() {
                                return None;
                            }
                            // SAFETY: as above.
                            let (cp, w) = unsafe { decode(b, i) };
                            let y = self.label(cp);
                            if (cp as usize) < self.table_len {
                                t.table(cp);
                            }
                            if y != f & self.label_mask {
                                return None;
                            }
                            i += w;
                            f >>= self.widths.label;
                            if f == 0 {
                                break;
                            }
                        }
                        if i == b.len() {
                            return None;
                        }
                        base = ((v >> self.base_shift) & self.base_mask) as usize;
                        continue;
                    }
                    return None;
                }
                return self.leaf(v, &b[i..], t);
            }
            i += w;
            if i == b.len() {
                return (v & self.word_bit != 0)
                    .then_some(((v >> self.inner_id_shift) & self.id_mask) as u32);
            }
            base = ((v >> self.base_shift) & self.base_mask) as usize;
        }
    }

    /// The leaf `v` against the probe's rest from the edge character on.
    #[inline(always)]
    fn leaf<T: Trace>(&self, v: u64, rest: &[u8], t: &mut T) -> Option<u32> {
        let id = ((v >> 2) & self.id_mask) as u32;
        if v & 2 != 0 {
            let len = ((v >> self.len_shift) & 3) as usize + 1;
            if rest.len() != len {
                return None;
            }
            let want = (v >> self.inline_shift) as u32;
            // The 1-4 bytes as one little-endian word, from two overlapping fixed-width loads:
            // a copy of a run-time length is a `memcpy` call. An overlapped byte is ORed with
            // itself.
            let got = if len == 1 {
                u32::from(rest[0])
            } else {
                let lo = u16::from_le_bytes([rest[0], rest[1]]);
                let hi = u16::from_le_bytes([rest[len - 2], rest[len - 1]]);
                u32::from(lo) | u32::from(hi) << (8 * (len - 2))
            };
            return (got == want).then_some(id);
        }
        let len = ((v >> self.len_shift) & 0xFF) as usize;
        if len < ESCAPE {
            if rest.len() != len {
                return None;
            }
            let off = ((v >> self.off_shift) & self.off_mask) as usize;
            t.tail(off, len);
            // SAFETY: `validate` held `off + len <= tail_len`.
            let eq = unsafe { eq_bytes(self.blob.as_ptr().add(self.tail_at + off), rest) };
            return eq.then_some(id);
        }
        self.leaf_escaped(v, rest, id, t)
    }

    #[cold]
    #[inline(never)]
    fn leaf_escaped<T: Trace>(&self, v: u64, rest: &[u8], id: u32, t: &mut T) -> Option<u32> {
        let (off, len) = self.tail_span(v);
        t.tail(off - 4, len + 4);
        (rest.len() == len && &self.blob[self.tail_at + off..self.tail_at + off + len] == rest)
            .then_some(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check<const S: usize>(keys: &[&str], inline_max: usize) {
        let mut keys = keys.to_vec();
        keys.sort_unstable();
        let keys = &keys[..];
        let d = Bda2::<S>::build(keys, inline_max).expect("build");
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(d.id(k), Some(i as u32), "member {k:?}");
        }
        for p in ["", "a", "zz", "\u{7f}", "北", "ab\u{0}", "\u{10348}"] {
            assert_eq!(
                d.id(p),
                keys.binary_search(&p).ok().map(|i| i as u32),
                "{p:?}"
            );
        }
    }

    #[test]
    fn small_sets() {
        let sets: &[&[&str]] = &[
            &["a"],
            &["", "a", "ab", "abc", "abd", "b"],
            &["北京", "北京大学", "大学", "大学生"],
            &["\u{0}", "\u{0}\u{0}", "a\u{0}b"],
            &["x", "y\u{10348}", "y\u{10348}z", "yz"],
            &["aaaaaaaaaaaaaaaaaaaa1", "aaaaaaaaaaaaaaaaaaaa2", "b"],
        ];
        for keys in sets {
            for inline_max in [0, 3, 4] {
                check::<8>(keys, inline_max);
                check::<7>(keys, inline_max);
            }
        }
    }

    #[test]
    fn an_escaped_suffix() {
        let long = "q".repeat(600);
        let longer = format!("{long}r");
        let keys = ["a".to_string(), format!("b{long}"), format!("c{longer}")];
        let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        let d = Bda2::<8>::build(&refs, 4).expect("build");
        assert_eq!(d.stats.escaped, 2);
        check::<8>(&refs, 4);
        assert_eq!(d.id(&format!("b{longer}")), None);
        assert_eq!(d.id(&format!("c{long}")), None);
    }

    #[test]
    fn unsorted_is_refused() {
        assert!(matches!(
            Bda2::<8>::build(&["b", "a"], 4),
            Err(BuildError::NotSorted)
        ));
    }
}
