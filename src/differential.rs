//! Every builder against one oracle, for the `build_differential` fuzz target: see
//! `fuzzing::build_differential`.
//!
//! The oracle is the input's distinct keys sorted in byte order, which is what every ordered
//! index numbers by. The keyless hash indexes are held to the same keys grouped by their 128-bit
//! hash pair, since two keys equal in both hashes are one key to them by contract.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::hash::hash_pair;
use crate::{
    ClosedHashIndex, CompactHashIndex, DictIndex, DoubleArrayIndex, HashedDictIndex,
    PerfectHashIndex, StringIndex,
};

const BLOCKS: [usize; 8] = [1, 2, 3, 4, 7, 16, 64, 256];
const COMPACT_BITS: [u32; 4] = [1, 8, 13, 64];
const HASHED_BITS: [u32; 4] = [0, 1, 8, 32];
/// The occurrence walk's text: the input keys joined, up to this many bytes.
const TEXT: usize = 2048;
/// Bytes of the input read. The builders run on each input under the fuzzer's comparison hooks,
/// and a seed of 58 KB took seconds where one of 4 KB takes a fraction of one; a placement or a
/// numbering bug shows on a few hundred keys.
const INPUT: usize = 4096;

struct Oracle<'a> {
    /// The distinct keys in byte order; a key's id is its position.
    sorted: Vec<&'a str>,
    /// Keys that are not members: each key with a character more, a NUL more, one character less.
    strangers: Vec<String>,
}

impl Oracle<'_> {
    fn id(&self, q: &str) -> Option<u64> {
        self.sorted.binary_search(&q).ok().map(|i| i as u64)
    }

    /// The keys `text` starts with, as `(end, id)`, shortest first.
    ///
    /// The keys that start with `text[..d]` are one run of `sorted`, the one equal to it first,
    /// then the rest by their byte `d`; each byte narrows the run by two bisections on that byte
    /// alone, so a long key costs its length and not its length squared.
    fn prefixes(&self, text: &str) -> Vec<(usize, u64)> {
        let mut out = Vec::new();
        let (mut lo, mut hi) = (0, self.sorted.len());
        let bytes = text.as_bytes();
        for end in 0..=bytes.len() {
            if end > 0 {
                let (d, c) = (end - 1, bytes[end - 1]);
                lo += self.sorted[lo..hi].partition_point(|k| k.len() <= d || k.as_bytes()[d] < c);
                hi = lo + self.sorted[lo..hi].partition_point(|k| k.as_bytes()[d] == c);
            }
            if lo == hi {
                break;
            }
            if text.is_char_boundary(end) && self.sorted[lo].len() == end {
                out.push((end, lo as u64));
            }
        }
        out
    }

    fn probes(&self) -> impl Iterator<Item = &str> {
        self.sorted
            .iter()
            .copied()
            .chain(self.strangers.iter().map(String::as_str))
    }
}

/// Build the double array and one other family over the keys `data` spells, compare each index
/// with the oracle, write it out, load it back and compare again. The first byte picks the family
/// (its top two bits), the dictionary's block and a fingerprint width; the rest, up to [`INPUT`]
/// bytes in all, is UTF-8, lossily, one key a line. Returns the distinct keys.
///
/// One family an input, not all of them: a dictionary's build trains its symbol table, which
/// cost more than the other builds together, and the double array, whose build changes next, is
/// the one every input reaches.
pub(crate) fn build_and_compare(data: &[u8]) -> usize {
    let Some((&options, rest)) = data[..data.len().min(INPUT)].split_first() else {
        return 0;
    };
    let text = String::from_utf8_lossy(rest);
    let keys: Vec<&str> = text.split('\n').collect();
    let sorted: Vec<&str> = keys
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut strangers = Vec::new();
    for k in &sorted {
        for s in [format!("{k}a"), format!("{k}\0"), {
            let mut s = k.to_string();
            s.pop();
            s
        }] {
            if sorted.binary_search(&s.as_str()).is_err() {
                strangers.push(s);
            }
        }
    }
    let o = Oracle { sorted, strangers };
    let mut joined = String::new();
    for k in &keys {
        if joined.len() + k.len() > TEXT {
            break;
        }
        joined.push_str(k);
    }

    let block = BLOCKS[usize::from(options & 7)];
    let width = usize::from(options >> 3 & 3);
    double_array(&keys, &o, &joined);
    match options >> 6 {
        0 => string_index(&keys, &o),
        1 => {
            let dict = dict_index(&keys, &o, block);
            hashed_dict(dict, &o, &hash_groups(&o), HASHED_BITS[width]);
        }
        2 => perfect_hash(&keys, &o),
        _ => {
            let groups = hash_groups(&o);
            compact_hash(&keys, &o, &groups, COMPACT_BITS[width]);
            closed_hash(&keys, &o, &groups);
        }
    }
    o.sorted.len()
}

fn double_array(keys: &[&str], o: &Oracle, text: &str) {
    let alphabet = o
        .sorted
        .iter()
        .flat_map(|k| k.chars())
        .collect::<HashSet<_>>()
        .len();
    let built = DoubleArrayIndex::build(keys);
    if alphabet > 65_535 {
        assert!(built.is_err(), "a double array over {alphabet} characters");
        return;
    }
    let idx = built.expect("a double array builds");
    let blob = idx.to_bytes();
    let back = DoubleArrayIndex::from_bytes(&blob).expect("a double array loads its own blob");
    assert_eq!(
        back.to_bytes(),
        blob,
        "the double array's blob changed on a load"
    );
    let again = DoubleArrayIndex::build(&o.sorted).expect("a double array builds");
    assert_eq!(
        again.to_bytes(),
        blob,
        "sorted input built another double array"
    );
    for idx in [&idx, &back] {
        assert_eq!(idx.len(), o.sorted.len());
        for q in o.probes() {
            assert_eq!(idx.id(q), o.id(q), "double array: id({q:?})");
            let want = o.prefixes(q);
            let mut got = Vec::new();
            idx.for_each_common_prefix(q, |end, id| got.push((end, id)));
            assert_eq!(got, want, "double array: common prefixes of {q:?}");
            assert_eq!(
                idx.longest_prefix(q).map(|(k, id)| (k.len(), id)),
                want.last().copied(),
                "double array: longest prefix of {q:?}"
            );
        }
        let mut want = Vec::new();
        for (start, _) in text.char_indices() {
            for (end, id) in o.prefixes(&text[start..]) {
                if end > 0 {
                    want.push((start, start + end, id));
                }
            }
        }
        let mut got = Vec::new();
        idx.for_each_occurrence(text, |start, end, id| got.push((start, end, id)));
        assert_eq!(got, want, "double array: occurrences in {text:?}");
    }
}

fn string_index(keys: &[&str], o: &Oracle) {
    let idx = StringIndex::build(keys).expect("a string index builds");
    let blob = idx.to_bytes();
    let sorted = StringIndex::build_sorted(&o.sorted).expect("a string index builds");
    assert_eq!(
        sorted.to_bytes(),
        blob,
        "sorted input built another string index"
    );
    let back = StringIndex::from_untrusted_bytes(&blob).expect("a string index loads its blob");
    for idx in [&idx, &back] {
        assert_eq!(idx.len(), o.sorted.len());
        for q in o.probes() {
            assert_eq!(idx.id(q), o.id(q), "string index: id({q:?})");
        }
        for (id, k) in o.sorted.iter().enumerate() {
            assert_eq!(
                idx.key(id as u64).as_deref(),
                Some(*k),
                "string index: key({id})"
            );
        }
        assert_eq!(idx.key(o.sorted.len() as u64), None);
    }
}

/// The plain dictionary at `block`, and the labelled one where labels apply; returns the plain
/// one, which the hashed dictionary is built over.
fn dict_index(keys: &[&str], o: &Oracle, block: usize) -> DictIndex {
    let idx = DictIndex::build_with_block(keys, block).expect("a dictionary builds");
    let blob = idx.to_bytes();
    let sorted = DictIndex::build_sorted_with_block(&o.sorted, block).expect("a dictionary builds");
    assert_eq!(
        sorted.to_bytes(),
        blob,
        "sorted input built another dictionary"
    );
    let labelled = DictIndex::build_labelled(keys, block).expect("a labelled dictionary builds");
    let mut all = vec![
        idx,
        DictIndex::from_bytes(&blob).expect("a dictionary loads its blob"),
    ];
    if let Some(labelled) = labelled {
        let blob = labelled.to_bytes();
        all.push(labelled);
        all.push(DictIndex::from_bytes(&blob).expect("a labelled dictionary loads its blob"));
    }
    let probes: Vec<&str> = o.probes().collect();
    for idx in &all {
        assert_eq!(idx.len(), o.sorted.len());
        for q in &probes {
            assert_eq!(idx.id(q), o.id(q), "dictionary: id({q:?})");
        }
        let want: Vec<_> = probes.iter().map(|q| o.id(q)).collect();
        assert_eq!(idx.ids_of(&probes), want, "dictionary: ids_of");
        for (id, k) in o.sorted.iter().enumerate() {
            assert_eq!(
                idx.key(id as u64).as_deref(),
                Some(*k),
                "dictionary: key({id})"
            );
        }
        assert_eq!(idx.key(o.sorted.len() as u64), None);
    }
    all.swap_remove(0)
}

fn perfect_hash(keys: &[&str], o: &Oracle) {
    let plain = PerfectHashIndex::build(keys).expect("a perfect hash builds");
    let fp = PerfectHashIndex::build_with_fingerprints(keys).expect("a perfect hash builds");
    let n = o.sorted.len();
    let probes: Vec<&str> = o.probes().collect();
    let mut all = Vec::new();
    for idx in [plain, fp] {
        let blob = idx.to_bytes().expect("a perfect hash writes its blob");
        let back = PerfectHashIndex::from_bytes(&blob).expect("a perfect hash loads its blob");
        all.push(idx);
        all.push(back);
    }
    let ids: Vec<Option<u32>> = o.sorted.iter().map(|k| all[0].id(k)).collect();
    let distinct: HashSet<u32> = ids
        .iter()
        .map(|id| id.expect("a member has an id"))
        .collect();
    assert_eq!(distinct.len(), n, "perfect hash: two keys share an id");
    for idx in &all {
        assert_eq!(idx.len(), n);
        for (k, &id) in o.sorted.iter().zip(&ids) {
            let id = id.expect("a member has an id");
            assert!((id as usize) < n, "perfect hash: id({k:?}) = {id} of {n}");
            assert_eq!(idx.id(k), Some(id), "perfect hash: id({k:?})");
            assert_eq!(idx.id_unchecked(k), id, "perfect hash: id_unchecked({k:?})");
            assert_eq!(idx.key(id), Some(*k), "perfect hash: key({id})");
        }
        for q in &o.strangers {
            assert_eq!(idx.id(q), None, "perfect hash: id({q:?})");
        }
        let want: Vec<_> = probes.iter().map(|q| idx.id(q)).collect();
        assert_eq!(idx.ids_of(&probes), want, "perfect hash: ids_of");
        assert_eq!(idx.key(n as u32), None);
    }
}

/// The keys grouped by their hash pair: what the keyless indexes can tell apart.
fn hash_groups<'a>(o: &Oracle<'a>) -> Vec<Vec<&'a str>> {
    let mut by_pair: HashMap<(u64, u64), Vec<&str>> = HashMap::new();
    for k in &o.sorted {
        by_pair.entry(hash_pair(k)).or_default().push(k);
    }
    by_pair.into_values().collect()
}

/// Every group of keys answers one id of its own, the ids `0..groups.len()`.
fn assert_dense(what: &str, groups: &[Vec<&str>], id: impl Fn(&str) -> u32) {
    let mut seen = HashSet::new();
    for g in groups {
        let first = id(g[0]);
        assert!(
            (first as usize) < groups.len(),
            "{what}: id({:?}) = {first}",
            g[0]
        );
        for k in g {
            assert_eq!(id(k), first, "{what}: keys of one hash pair, {k:?}");
        }
        assert!(
            seen.insert(first),
            "{what}: two hash pairs share id {first}"
        );
    }
}

fn compact_hash(keys: &[&str], o: &Oracle, groups: &[Vec<&str>], bits: u32) {
    let idx = CompactHashIndex::build_bits(keys, bits).expect("a compact hash builds");
    let blob = idx.to_bytes().expect("a compact hash writes its blob");
    let back = CompactHashIndex::from_bytes(&blob).expect("a compact hash loads its blob");
    let probes: Vec<&str> = o.probes().collect();
    for idx in [&idx, &back] {
        let n = idx.len();
        assert_eq!(n, groups.len(), "compact hash: len");
        assert_dense("compact hash", groups, |k| {
            let id = idx.id(k).expect("compact hash: a member is found");
            assert_eq!(idx.id_unchecked(k), id, "compact hash: id_unchecked({k:?})");
            id
        });
        for q in &o.strangers {
            assert!(
                idx.id(q).is_none_or(|id| (id as usize) < n),
                "compact hash: id({q:?})"
            );
        }
        let want: Vec<_> = probes.iter().map(|q| idx.id(q)).collect();
        assert_eq!(idx.ids_of(&probes), want, "compact hash: ids_of");
    }
}

fn closed_hash(keys: &[&str], o: &Oracle, groups: &[Vec<&str>]) {
    let idx = ClosedHashIndex::build(keys).expect("a closed hash builds");
    let blob = idx.to_bytes();
    let back = ClosedHashIndex::from_bytes(&blob).expect("a closed hash loads its blob");
    let probes: Vec<&str> = o.probes().collect();
    for idx in [&idx, &back] {
        let n = idx.len();
        assert_eq!(n, groups.len(), "closed hash: len");
        assert_dense("closed hash", groups, |k| idx.id(k));
        for q in &o.strangers {
            assert!((idx.id(q) as usize) < n, "closed hash: id({q:?})");
        }
        let want: Vec<_> = probes.iter().map(|q| idx.id(q)).collect();
        assert_eq!(idx.ids_of(&probes), want, "closed hash: ids_of");
    }
}

fn hashed_dict(dict: DictIndex, o: &Oracle, groups: &[Vec<&str>], bits: u32) {
    let built = HashedDictIndex::from_dict(dict, bits);
    if groups.len() < o.sorted.len() {
        assert!(
            built.is_err(),
            "a hashed dictionary over keys equal in both hashes"
        );
        return;
    }
    let idx = built.expect("a hashed dictionary builds");
    let blob = idx.to_bytes();
    let back = HashedDictIndex::from_bytes(&blob).expect("a hashed dictionary loads its blob");
    let n = o.sorted.len() as u64;
    let probes: Vec<&str> = o.probes().collect();
    for idx in [&idx, &back] {
        assert_eq!(idx.len(), o.sorted.len());
        for (rank, k) in o.sorted.iter().enumerate() {
            let rank = rank as u64;
            assert_eq!(idx.id(k), Some(rank), "hashed dictionary: id({k:?})");
            assert_eq!(
                idx.id_unchecked(k),
                rank,
                "hashed dictionary: id_unchecked({k:?})"
            );
        }
        for q in &o.strangers {
            let id = idx.id(q);
            assert!(
                if bits == 0 {
                    id.is_none()
                } else {
                    id.is_none_or(|id| id < n)
                },
                "hashed dictionary at {bits} bits: id({q:?}) = {id:?}"
            );
        }
        let want: Vec<_> = probes.iter().map(|q| idx.id(q)).collect();
        assert_eq!(idx.ids_of(&probes), want, "hashed dictionary: ids_of");
    }
}
