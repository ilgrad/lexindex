//! What a blob is, from its header alone. [`inspect`] names the kind and the format and reads the
//! sizes a caller would otherwise have to load the blob to learn: nothing is decoded, nothing is
//! verified, so it is total on any bytes and instant on any size — an overlay excepted, whose
//! retired ids are counted from its tombstone words, one byte per eight ids. A blob from before
//! 1.0 is named as such, with the type to rebuild.

use crate::IndexError;

/// Which structure wrote a blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BlobKind {
    StringIndex,
    PerfectHashIndex,
    CompactHashIndex,
    ClosedHashIndex,
    DictIndex,
    /// A standalone minimal perfect hash, the region the three hash indexes embed.
    Mphf,
    Overlay,
    HashedDictIndex,
    DoubleArrayIndex,
}

/// What [`inspect`] reads out of a blob's header.
///
/// Every field comes from the framing and none is checked against the contents: a blob that
/// inspects cleanly may still fail to load, and the sizes are what the header claims. The checksums
/// are the loaders' business.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlobInfo {
    pub kind: BlobKind,
    /// The four-byte magic as text — `"BMP9"` — which is the format version.
    pub format: String,
    /// The whole blob, in bytes.
    pub bytes: u64,
    /// Keys the blob holds; for an overlay, the live keys. `None` only for an overlay whose base
    /// this crate did not write, since its key count is inside a header this crate cannot read.
    pub keys: Option<u64>,
    /// `CompactHashIndex` and `HashedDictIndex`: the fingerprint width.
    pub fingerprint_bits: Option<u32>,
    /// The minimal perfect hash's region, for the kinds that hold one; `8 * mph_bytes / keys` is
    /// its bits per key.
    pub mph_bytes: Option<u64>,
    /// `PerfectHashIndex`: the key arena, with the ranks of a `BMPA` blob's sorted ids but not
    /// the rank -> slot table after it; `CompactHashIndex`: the fingerprint table;
    /// `DictIndex`: the head keys and the front-coded block data; `HashedDictIndex`: the rank
    /// table, the dictionary being the blob less that, the perfect hash and the side table;
    /// `DoubleArrayIndex`: the slot array, eight bytes a slot, the rest being the header and the
    /// character tables.
    pub arena_bytes: Option<u64>,
    /// Keys in the hash indexes' collision side table.
    pub side_entries: Option<u64>,
    /// What an overlay carries on top of its base.
    pub overlay: Option<OverlayInfo>,
}

/// An overlay's own sections, and its base inspected in turn.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OverlayInfo {
    /// [`OverlayBase::BASE_TAG`](crate::OverlayBase::BASE_TAG) of the base.
    pub base_tag: u8,
    /// The base region inspected, when the tag is one of this crate's.
    pub base: Option<Box<BlobInfo>>,
    /// Keys added on top of the base.
    pub additions: u64,
    /// Ids retired by a removal.
    pub retired: u64,
}

const TRUNCATED: IndexError =
    IndexError::Format("blob truncated: a length in the header runs past the end");
const INCONSISTENT: IndexError =
    IndexError::Format("overlay header is inconsistent: its counts do not add up");
const NESTED: IndexError = IndexError::Format(
    "an overlay's base region is itself an overlay, which nothing in this crate writes",
);

/// A blob by ranges, so that one parser serves a slice and a file read in pieces.
trait Source {
    fn len(&self) -> u64;
    fn read(&mut self, at: u64, len: usize) -> Result<Vec<u8>, IndexError>;
}

impl Source for &[u8] {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }

    fn read(&mut self, at: u64, len: usize) -> Result<Vec<u8>, IndexError> {
        let at = usize::try_from(at).map_err(|_| TRUNCATED)?;
        let end = at
            .checked_add(len)
            .filter(|&e| e <= <[u8]>::len(self))
            .ok_or(TRUNCATED)?;
        Ok(self[at..end].to_vec())
    }
}

struct FileSource {
    file: std::fs::File,
    len: u64,
}

impl Source for FileSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read(&mut self, at: u64, len: usize) -> Result<Vec<u8>, IndexError> {
        use std::io::{Read, Seek, SeekFrom};
        self.file.seek(SeekFrom::Start(at))?;
        let mut buf = vec![0u8; len];
        match self.file.read_exact(&mut buf) {
            Ok(()) => Ok(buf),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Err(TRUNCATED),
            Err(e) => Err(e.into()),
        }
    }
}

/// A region of a source: the whole blob, or the base inside an overlay.
struct Window<'a> {
    src: &'a mut dyn Source,
    start: u64,
    len: u64,
}

impl Window<'_> {
    fn bytes(&mut self, at: u64, n: usize) -> Result<Vec<u8>, IndexError> {
        at.checked_add(n as u64)
            .filter(|&end| end <= self.len)
            .ok_or(TRUNCATED)?;
        self.src.read(self.start + at, n)
    }

    fn u32(&mut self, at: u64) -> Result<u32, IndexError> {
        Ok(u32::from_le_bytes(
            self.bytes(at, 4)?.try_into().expect("4 bytes"),
        ))
    }

    fn u64(&mut self, at: u64) -> Result<u64, IndexError> {
        Ok(u64::from_le_bytes(
            self.bytes(at, 8)?.try_into().expect("8 bytes"),
        ))
    }

    fn sub(&mut self, start: u64, len: u64) -> Result<Window<'_>, IndexError> {
        start
            .checked_add(len)
            .filter(|&end| end <= self.len)
            .ok_or(TRUNCATED)?;
        Ok(Window {
            src: self.src,
            start: self.start + start,
            len,
        })
    }
}

fn info(kind: BlobKind, format: String, bytes: u64, keys: u64) -> BlobInfo {
    BlobInfo {
        kind,
        format,
        bytes,
        keys: Some(keys),
        fingerprint_bits: None,
        mph_bytes: None,
        arena_bytes: None,
        side_entries: None,
        overlay: None,
    }
}

/// `whole - parts`, or the truncation error when the parts do not fit.
fn rest<const N: usize>(whole: u64, parts: [u64; N]) -> Result<u64, IndexError> {
    parts
        .iter()
        .try_fold(whole, |acc, &p| acc.checked_sub(p))
        .ok_or(TRUNCATED)
}

fn parse(w: &mut Window, nested: bool) -> Result<BlobInfo, IndexError> {
    let magic = w
        .bytes(0, 4)
        .map_err(|_| IndexError::Format("not a lexindex blob: shorter than a magic"))?;
    let format = String::from_utf8_lossy(&magic).into_owned();
    let bytes = w.len;
    match &magic[..] {
        b"BIX4" => {
            // `[magic 4][fst]`; the transducer's footer is `[len u64][root u64][check u32]` from
            // its third format on, and `[len u64][root u64]` before that.
            let version = w.u64(4)?;
            let footer = if version >= 3 { 20 } else { 16 };
            let keys = w.u64(bytes.checked_sub(footer).ok_or(TRUNCATED)?)?;
            Ok(info(BlobKind::StringIndex, format, bytes, keys))
        }
        b"BMP9" => {
            // `[magic 4][n u64][mph_len u64][side_len u32][payload u64][check u32]`
            w.bytes(0, 36)?;
            let (n, mph, side) = (w.u64(4)?, w.u64(12)?, u64::from(w.u32(20)?));
            let mut i = info(BlobKind::PerfectHashIndex, format, bytes, n);
            i.mph_bytes = Some(mph);
            i.side_entries = Some(side);
            i.arena_bytes = Some(rest(bytes, [36, mph, side * 12])?);
            Ok(i)
        }
        b"BMPA" => {
            // `[magic 4][n u64][mph_len u64][side_len u32][flags u8][rank_bytes u8][0 u16]
            // [payload u64][check u32]`, then the perfect hash, the arena, the rank -> slot table
            // where flag 4 keeps one -- ceil(log2 n) bits a key and 7 bytes of padding -- and the
            // side table.
            w.bytes(0, 40)?;
            let (n, mph, side) = (w.u64(4)?, w.u64(12)?, u64::from(w.u32(20)?));
            let inverse = if w.bytes(24, 1)?[0] & 4 != 0 {
                let bits = u64::from(u64::BITS - (n.max(2) - 1).leading_zeros());
                n.checked_mul(bits).ok_or(TRUNCATED)?.div_ceil(8) + 7
            } else {
                0
            };
            let mut i = info(BlobKind::PerfectHashIndex, format, bytes, n);
            i.mph_bytes = Some(mph);
            i.side_entries = Some(side);
            i.arena_bytes = Some(rest(bytes, [40, mph, inverse, side * 12])?);
            Ok(i)
        }
        b"BCH9" => {
            // `[magic 4][n u64][fp_bits u32][mph_len u64][side_len u32][payload u64][check u32]`
            w.bytes(0, 40)?;
            let (n, fp, mph, side) = (w.u64(4)?, w.u32(12)?, w.u64(16)?, u64::from(w.u32(24)?));
            let mut i = info(BlobKind::CompactHashIndex, format, bytes, n);
            i.fingerprint_bits = Some(fp);
            i.mph_bytes = Some(mph);
            i.side_entries = Some(side);
            i.arena_bytes = Some(rest(bytes, [40, mph, side * 20])?);
            Ok(i)
        }
        b"BCL3" => {
            // `[magic 4][n u64][mph_len u64][side_len u32][payload u64][check u32]`
            w.bytes(0, 36)?;
            let (n, mph, side) = (w.u64(4)?, w.u64(12)?, u64::from(w.u32(20)?));
            let mut i = info(BlobKind::ClosedHashIndex, format, bytes, n);
            i.mph_bytes = Some(mph);
            i.side_entries = Some(side);
            // Nothing follows the side table; a blob shorter than its header claims is truncated.
            rest(bytes, [36, mph, side * 20])?;
            Ok(i)
        }
        b"BDX1" | b"BDX2" | b"BDX3" | b"BDX4" | b"BDX5" => {
            // `[magic 4][n u64][block u32][heads u64][data u64][table u32][payload u64]…` in all
            // five, then the offset widths and the microblock size `BDX2` added, and the header
            // codes and the phrase dictionary `BDX3` did. `BDX4` is `BDX3` with its keys spelled
            // in a character code, stored last; `BDX5` is `BDX3` whose dictionary section holds
            // trie labels behind the phrases, the same length field covering both. A blob this
            // version refuses to load still says what it is here.
            let one = &magic == b"BDX1";
            let coded = &magic == b"BDX4";
            let three = &magic == b"BDX3" || coded || &magic == b"BDX5";
            let header: u64 = if one {
                48
            } else if three {
                72
            } else {
                56
            };
            w.bytes(0, header as usize)?;
            let (n, block) = (w.u64(4)?, u64::from(w.u32(12)?));
            let (heads, data, table) = (w.u64(16)?, w.u64(24)?, u64::from(w.u32(32)?));
            let mut i = info(BlobKind::DictIndex, format, bytes, n);
            let keyed = heads.checked_add(data).ok_or(TRUNCATED)?;
            i.arena_bytes = Some(keyed);
            // The per-block arrays follow the keys; a block size of zero is not a blob this crate
            // wrote, and reads as no blocks rather than a division by it.
            let blocks = if block == 0 { 0 } else { n.div_ceil(block) };
            let arrays = if one {
                blocks.checked_mul(20).ok_or(TRUNCATED)?
            } else {
                // A sample a block, and an offset array per level: one base a superblock, one
                // delta an entry, at the widths the header names.
                let widths = w.bytes(44, 4)?;
                let shift = u32::from(widths[2]);
                if shift >= 32 {
                    return Err(TRUNCATED);
                }
                let packed = |count: u64, width: u8| -> Option<u64> {
                    let bases = count.div_ceil(1 << shift).checked_mul(8)?;
                    let deltas = match count {
                        0 => 0,
                        count => count
                            .checked_mul(u64::from(width))?
                            .div_ceil(8)
                            .checked_add(8)?,
                    };
                    bases.checked_add(deltas)
                };
                let micros = match w.bytes(48, 2) {
                    Ok(m) => {
                        let micro = u64::from(u16::from_le_bytes([m[0], m[1]]));
                        // No array when a block is one microblock; nor for a size the crate
                        // never writes.
                        if blocks == 0 || micro == 0 || micro >= block {
                            0
                        } else {
                            let full = blocks - 1;
                            full.checked_mul(block.div_ceil(micro))
                                .and_then(|m| m.checked_add((n - full * block).div_ceil(micro)))
                                .ok_or(TRUNCATED)?
                        }
                    }
                    _ => 0,
                };
                // `BDX3` stores a microblock start inside its own block, so that array carries
                // deltas and no bases; `BDX2` measured them from the blob and carried both.
                let micro_section = |count: u64, width: u8| -> Option<u64> {
                    match count {
                        0 => Some(0),
                        _ if !three => packed(count, width),
                        count => count
                            .checked_mul(u64::from(width))?
                            .div_ceil(8)
                            .checked_add(8),
                    }
                };
                packed(blocks, widths[0])
                    .and_then(|s| s.checked_add(packed(blocks, widths[1])?))
                    .and_then(|s| s.checked_add(micro_section(micros, widths[3])?))
                    .ok_or(TRUNCATED)?
            };
            // One header code a shard and a kind, between the block data and the arrays, and the
            // phrase dictionary the blob's shards share, between the codes and the arrays.
            let (codes, phrases) = if three {
                (u64::from(w.u32(52)?), u64::from(w.u32(58)?))
            } else {
                (0, 0)
            };
            let chars = if coded { u64::from(w.u32(62)?) } else { 0 };
            rest(
                bytes,
                [header + table, keyed, codes, phrases, arrays, chars],
            )?;
            Ok(i)
        }
        b"BHD2" => {
            // `[magic 4][n u64][fp_bits u32][dict_len u64][mph_len u64][side_len u32][payload
            // u64][check u32]`, then the dictionary's own blob, the MPH, the ranks and the side.
            w.bytes(0, 48)?;
            let (n, fp, dict) = (w.u64(4)?, w.u32(12)?, w.u64(16)?);
            let (mph, side) = (w.u64(24)?, u64::from(w.u32(32)?));
            let mut i = info(BlobKind::HashedDictIndex, format, bytes, n);
            i.fingerprint_bits = Some(fp);
            i.mph_bytes = Some(mph);
            i.side_entries = Some(side);
            i.arena_bytes = Some(rest(bytes, [48, dict, mph, side * 24])?);
            Ok(i)
        }
        b"BDA1" => {
            // `[magic 4][n u64][empty u64][slots u64][table u32][supp u32][max_label u32][payload
            // u64][reserved 12][check u32]`, then the slots, the code table and the supplementary
            // characters.
            w.bytes(0, 64)?;
            let (n, slots) = (w.u64(4)?, w.u64(20)?);
            let (table, supp) = (u64::from(w.u32(28)?), u64::from(w.u32(32)?));
            let mut i = info(BlobKind::DoubleArrayIndex, format, bytes, n);
            let slot_bytes = slots.checked_mul(8).ok_or(TRUNCATED)?;
            i.arena_bytes = Some(slot_bytes);
            rest(bytes, [64, slot_bytes, 2 * table, 8 * supp])?;
            Ok(i)
        }
        b"MPH1" | b"MPH2" | b"MPH3" => {
            // `[magic 4][version u16][reserved u16][n u64]…`
            let n = w.u64(8)?;
            let mut i = info(BlobKind::Mphf, format, bytes, n);
            i.mph_bytes = Some(bytes);
            Ok(i)
        }
        b"OVL2" => {
            if nested {
                return Err(NESTED);
            }
            // `[magic 4][tag u8][base len u64][additions u64][addition bytes u64][tombstone
            // words u64][payload u64][check u32]`, then the three sections in that order.
            w.bytes(0, 49)?;
            let tag = w.bytes(4, 1)?[0];
            let (base_len, additions, added_bytes, words) =
                (w.u64(5)?, w.u64(13)?, w.u64(21)?, w.u64(29)?);
            let tail = rest(bytes, [49, base_len, added_bytes])?;
            // Every addition costs at least its four-byte length prefix.
            if additions
                .checked_mul(4)
                .is_none_or(|floor| floor > added_bytes)
            {
                return Err(INCONSISTENT);
            }
            if tail != words.checked_mul(8).ok_or(TRUNCATED)? {
                return Err(IndexError::Format(
                    "overlay tombstone length disagrees with the blob",
                ));
            }
            let retired = popcount(w, 49 + base_len + added_bytes, words)?;
            overlay(w, format, bytes, tag, 49, base_len, additions, retired)
        }
        b"OVL1" => {
            if nested {
                return Err(NESTED);
            }
            // `[magic 4][tag u8][base len u64][additions u64]`, then the base, the additions
            // (`u32` length, bytes), the tombstone word count as a `u64`, and the words.
            w.bytes(0, 21)?;
            let tag = w.bytes(4, 1)?[0];
            let (base_len, additions) = (w.u64(5)?, w.u64(13)?);
            let mut at = 21u64.checked_add(base_len).ok_or(TRUNCATED)?;
            for _ in 0..additions {
                let len = u64::from(w.u32(at)?);
                at = at.checked_add(4 + len).ok_or(TRUNCATED)?;
            }
            let words = w.u64(at)?;
            if rest(bytes, [at, 8, 0])? != words.checked_mul(8).ok_or(TRUNCATED)? {
                return Err(IndexError::Format(
                    "overlay tombstone length disagrees with the blob",
                ));
            }
            let retired = popcount(w, at + 8, words)?;
            overlay(w, format, bytes, tag, 21, base_len, additions, retired)
        }
        b"BMP8" => Err(IndexError::Format(crate::blob::REFUSED_BMP8)),
        b"BCH8" => Err(IndexError::Format(crate::blob::REFUSED_BCH8)),
        b"BCL2" => Err(IndexError::Format(crate::blob::REFUSED_BCL2)),
        b"BHD1" => Err(IndexError::Format(crate::blob::REFUSED_BHD1)),
        b"BMP1" | b"BMP2" | b"BMP3" | b"BMP4" | b"BMP5" | b"BMP6" | b"BMP7" => {
            Err(IndexError::Format(
                "a PerfectHashIndex blob from lexindex < 4.0, keyed on a hash this version no longer \
             computes; rebuild it from its keys with PerfectHashIndex::build",
            ))
        }
        b"BCH1" | b"BCH2" | b"BCH3" | b"BCH4" | b"BCH5" | b"BCH6" | b"BCH7" => {
            Err(IndexError::Format(
                "a CompactHashIndex blob from lexindex < 4.0, keyed on a hash this version no longer \
             computes, and which stores no keys; rebuild it from its keys with \
             CompactHashIndex::build_bits",
            ))
        }
        b"BCL1" => Err(IndexError::Format(
            "a ClosedHashIndex blob from lexindex < 4.0, keyed on a hash this version no longer \
             computes, and which stores no keys; rebuild it from its keys with \
             ClosedHashIndex::build",
        )),
        _ => Err(IndexError::Format("not a lexindex blob: unknown magic")),
    }
}

/// Set bits over `words` tombstone words at `at`, read 64 KiB at a time: the section is a byte
/// per eight ids, so an overlay over a billion keys has 125 MB of it, and none of that is held.
fn popcount(w: &mut Window, at: u64, words: u64) -> Result<u64, IndexError> {
    const CHUNK: u64 = 8192;
    let mut total = 0u64;
    let mut done = 0u64;
    while done < words {
        let take = (words - done).min(CHUNK);
        let chunk = w.bytes(at + done * 8, (take * 8) as usize)?;
        total += chunk
            .chunks_exact(8)
            .map(|c| u64::from(u64::from_le_bytes(c.try_into().expect("8 bytes")).count_ones()))
            .sum::<u64>();
        done += take;
    }
    Ok(total)
}

#[allow(clippy::too_many_arguments)]
fn overlay(
    w: &mut Window,
    format: String,
    bytes: u64,
    tag: u8,
    header: u64,
    base_len: u64,
    additions: u64,
    retired: u64,
) -> Result<BlobInfo, IndexError> {
    let base = match tag {
        1..=3 => Some(Box::new(parse(&mut w.sub(header, base_len)?, true)?)),
        _ => None,
    };
    let keys = match base.as_ref().and_then(|b| b.keys) {
        Some(k) => Some(
            k.checked_add(additions)
                .and_then(|n| n.checked_sub(retired))
                .ok_or(INCONSISTENT)?,
        ),
        None => None,
    };
    Ok(BlobInfo {
        kind: BlobKind::Overlay,
        format,
        bytes,
        keys,
        fingerprint_bits: None,
        mph_bytes: None,
        arena_bytes: None,
        side_entries: None,
        overlay: Some(OverlayInfo {
            base_tag: tag,
            base,
            additions,
            retired,
        }),
    })
}

/// What `bytes` is, from its header: the kind, the format and the sizes, without decoding or
/// verifying any of it. See [`BlobInfo`].
///
/// ```
/// # use lexindex::{inspect, BlobKind, StringIndex};
/// let blob = StringIndex::build(["apple", "banana"])?.to_bytes();
/// let info = inspect(&blob)?;
/// assert_eq!((info.kind, info.format.as_str(), info.keys), (BlobKind::StringIndex, "BIX4", Some(2)));
/// # Ok::<(), lexindex::IndexError>(())
/// ```
///
/// A blob from before 1.0 is an error that names the type to rebuild; bytes that are not a
/// lexindex blob at all, or a header whose lengths run past the end, are errors too. Total on
/// any input, like the loaders.
pub fn inspect(bytes: &[u8]) -> Result<BlobInfo, IndexError> {
    let mut src: &[u8] = bytes;
    let len = Source::len(&src);
    parse(
        &mut Window {
            src: &mut src,
            start: 0,
            len,
        },
        false,
    )
}

/// [`inspect`] over a file, reading only the header and the footer it needs rather than the
/// file — an index of gigabytes inspects in microseconds. An overlay's tombstone words are read as
/// well, 64 KiB at a time, to count its retired ids, and an `OVL1`'s addition records to find
/// them.
pub fn inspect_file(path: impl AsRef<std::path::Path>) -> Result<BlobInfo, IndexError> {
    let file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let mut src = FileSource { file, len };
    parse(
        &mut Window {
            src: &mut src,
            start: 0,
            len,
        },
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Overlay, StringIndex};

    fn keys() -> Vec<String> {
        (0..300).map(|i| format!("key-{i:04}")).collect()
    }

    #[test]
    fn a_string_index_inspects_to_its_key_count() {
        let blob = StringIndex::build(keys()).unwrap().to_bytes();
        let i = inspect(&blob).unwrap();
        assert_eq!(i.kind, BlobKind::StringIndex);
        assert_eq!(i.format, "BIX4");
        assert_eq!((i.keys, i.bytes), (Some(300), blob.len() as u64));
        assert_eq!(
            (
                i.mph_bytes,
                i.arena_bytes,
                i.side_entries,
                i.fingerprint_bits
            ),
            (None, None, None, None)
        );
        assert!(i.overlay.is_none());
        let empty = StringIndex::build(Vec::<String>::new()).unwrap().to_bytes();
        assert_eq!(inspect(&empty).unwrap().keys, Some(0));
    }

    #[cfg(feature = "mph")]
    #[test]
    fn the_hash_indexes_inspect_to_sections_that_add_up() {
        let blob = crate::PerfectHashIndex::build(keys())
            .unwrap()
            .to_bytes()
            .unwrap();
        let i = inspect(&blob).unwrap();
        assert_eq!(
            (i.kind, i.format.as_str(), i.keys),
            (BlobKind::PerfectHashIndex, "BMP9", Some(300))
        );
        assert_eq!(
            36 + i.mph_bytes.unwrap() + i.arena_bytes.unwrap() + 12 * i.side_entries.unwrap(),
            i.bytes
        );
        assert!(
            i.arena_bytes.unwrap() >= 300 * 8,
            "the arena holds every key"
        );
        let plain = i.arena_bytes.unwrap();

        // Sorted ids: two rank bytes a key in the arena, and 9 bits a key of rank -> slot table
        // after it, or none.
        let sorted = crate::PerfectHashOptions::new().with_sorted_ids(true);
        for (options, table) in [
            (sorted, (300 * 9u64).div_ceil(8) + 7),
            (sorted.with_key_lookup(false), 0),
        ] {
            let blob = crate::PerfectHashIndex::build_with_options(keys(), options)
                .unwrap()
                .to_bytes()
                .unwrap();
            let i = inspect(&blob).unwrap();
            assert_eq!(
                (i.kind, i.format.as_str(), i.keys),
                (BlobKind::PerfectHashIndex, "BMPA", Some(300))
            );
            assert_eq!(
                40 + i.mph_bytes.unwrap()
                    + i.arena_bytes.unwrap()
                    + table
                    + 12 * i.side_entries.unwrap(),
                i.bytes
            );
            assert!(i.arena_bytes.unwrap() >= plain + 300, "keys and ranks");
        }

        let blob = crate::CompactHashIndex::build_bits(keys(), 16)
            .unwrap()
            .to_bytes()
            .unwrap();
        let i = inspect(&blob).unwrap();
        assert_eq!(
            (i.kind, i.format.as_str(), i.keys),
            (BlobKind::CompactHashIndex, "BCH9", Some(300))
        );
        assert_eq!(i.fingerprint_bits, Some(16));
        assert_eq!(
            40 + i.mph_bytes.unwrap() + i.arena_bytes.unwrap() + 20 * i.side_entries.unwrap(),
            i.bytes
        );
        assert_eq!(i.arena_bytes, Some(300 * 2), "one fingerprint per key");

        let blob = crate::ClosedHashIndex::build(keys()).unwrap().to_bytes();
        let i = inspect(&blob).unwrap();
        assert_eq!(
            (i.kind, i.format.as_str(), i.keys),
            (BlobKind::ClosedHashIndex, "BCL3", Some(300))
        );
        assert_eq!((i.fingerprint_bits, i.arena_bytes), (None, None));
        assert_eq!(
            36 + i.mph_bytes.unwrap() + 20 * i.side_entries.unwrap(),
            i.bytes
        );

        let hashes: Vec<u64> = (1..=300u64)
            .map(|k| k.wrapping_mul(0x9E37_79B9_7F4A_7C15))
            .collect();
        let blob = crate::mphf::Mphf::build(&hashes).unwrap().to_bytes();
        let i = inspect(&blob).unwrap();
        assert_eq!(
            (i.kind, i.format.as_str(), i.keys, i.mph_bytes),
            (BlobKind::Mphf, "MPH3", Some(300), Some(blob.len() as u64))
        );
    }

    #[cfg(feature = "mph")]
    #[test]
    fn a_hashed_dict_index_inspects_to_sections_that_add_up() {
        let dict = crate::DictIndex::build(keys()).unwrap();
        let dict_bytes = dict.serialized_len() as u64;
        let blob = crate::HashedDictIndex::from_dict(dict, 8)
            .unwrap()
            .to_bytes();
        let i = inspect(&blob).unwrap();
        assert_eq!(
            (i.kind, i.format.as_str(), i.keys, i.fingerprint_bits),
            (BlobKind::HashedDictIndex, "BHD2", Some(300), Some(8))
        );
        // Nine bits of rank and eight of fingerprint a key.
        assert_eq!(i.arena_bytes, Some((300 * 17u64).div_ceil(8)));
        assert_eq!(
            48 + dict_bytes + i.mph_bytes.unwrap() + i.arena_bytes.unwrap(),
            i.bytes
        );
        assert_eq!(i.side_entries, Some(0));
        // A blob that ends inside the perfect hash its header places.
        let mut short = blob.clone();
        short.truncate(48 + dict_bytes as usize);
        assert!(
            inspect(&short)
                .unwrap_err()
                .to_string()
                .contains("truncated")
        );
    }

    #[test]
    fn a_double_array_index_inspects_to_sections_that_add_up() {
        let idx = crate::DoubleArrayIndex::build(["", "北京", "北京大学", "大学", "😀"]).unwrap();
        let blob = idx.to_bytes();
        let i = inspect(&blob).unwrap();
        assert_eq!(
            (i.kind, i.format.as_str(), i.keys, i.bytes),
            (
                BlobKind::DoubleArrayIndex,
                "BDA1",
                Some(5),
                blob.len() as u64
            )
        );
        let slots = u64::from_le_bytes(blob[20..28].try_into().unwrap());
        assert_eq!(i.arena_bytes, Some(8 * slots));
        assert!(
            inspect(&blob[..blob.len() - 1])
                .unwrap_err()
                .to_string()
                .contains("truncated")
        );
    }

    #[test]
    fn a_dict_index_inspects_to_its_keys_and_arena() {
        let keys: Vec<String> = (0..300).map(|i| format!("key-{i:03}")).collect();
        let idx = crate::DictIndex::build(&keys).unwrap();
        let blob = idx.to_bytes();
        let i = inspect(&blob).unwrap();
        assert_eq!(
            (i.kind, i.format.as_str(), i.keys, i.bytes),
            (BlobKind::DictIndex, "BDX3", Some(300), blob.len() as u64)
        );
        assert_eq!(
            (i.mph_bytes, i.side_entries, i.fingerprint_bits),
            (None, None, None)
        );
        // The keys and their block data, without the header, the symbol table and the ten
        // blocks' arrays.
        let arena = i.arena_bytes.unwrap();
        assert!(
            arena > 0 && arena + 64 + 10 * 8 < i.bytes,
            "{arena} of {}",
            i.bytes
        );
        // A header claiming more blocks than the blob holds is truncated, not a panic.
        let mut short = blob.clone();
        short[4..12].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(inspect(&short).is_err());
        short[4..12].copy_from_slice(&300u64.to_le_bytes());
        short[12..16].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(inspect(&short).unwrap().keys, Some(300));
    }

    #[test]
    fn a_dict_index_in_a_character_code_inspects_to_the_whole_blob() {
        // Five thousand keys out of a hundred ideographs: a corpus the build spells in a code.
        let mut x = 7u32;
        let keys: Vec<String> = (0..5000)
            .map(|i| {
                (0..2 + i % 4)
                    .map(|_| {
                        x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                        char::from_u32(0x4E00 + (x >> 16) % 100).unwrap()
                    })
                    .collect()
            })
            .collect();
        let idx = crate::DictIndex::build(&keys).unwrap();
        let blob = idx.to_bytes();
        let i = inspect(&blob).unwrap();
        assert_eq!(
            (i.kind, i.format.as_str(), i.keys, i.bytes),
            (
                BlobKind::DictIndex,
                "BDX4",
                Some(idx.len() as u64),
                blob.len() as u64
            )
        );
        // The code is the last section, and a blob cut inside it is truncated.
        let chars = idx.sections().chars as usize;
        assert!(chars > 0);
        assert!(inspect(&blob[..blob.len() - 1]).is_err());
        let mut long = blob.clone();
        long[62..66].copy_from_slice(&(blob.len() as u32).to_le_bytes());
        assert!(inspect(&long).is_err(), "a code longer than the blob");
    }

    #[test]
    fn an_overlay_inspects_its_base_and_its_edits() {
        let idx = StringIndex::build(keys()).unwrap();
        let base_bytes = idx.to_bytes().len() as u64;
        let mut ov = Overlay::new(idx);
        ov.add("added-1");
        ov.add("added-2");
        assert!(ov.remove("key-0000") && ov.remove("added-1"));
        let blob = ov.to_bytes().unwrap();
        let i = inspect(&blob).unwrap();
        assert_eq!(
            (i.kind, i.format.as_str(), i.keys),
            (BlobKind::Overlay, "OVL2", Some(300))
        );
        let o = i.overlay.unwrap();
        assert_eq!((o.base_tag, o.additions, o.retired), (1, 2, 2));
        let base = o.base.unwrap();
        assert_eq!(
            (base.kind, base.keys, base.bytes),
            (BlobKind::StringIndex, Some(300), base_bytes)
        );
    }

    /// An `OVL2` frame around `base` with the counts the header claims and the tombstone words
    /// given; the checksums stay zero, which `inspect` never reads.
    fn ovl2(base: &[u8], additions: u64, added: &[u8], words: &[u64]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"OVL2");
        out.push(1);
        out.extend_from_slice(&(base.len() as u64).to_le_bytes());
        out.extend_from_slice(&additions.to_le_bytes());
        out.extend_from_slice(&(added.len() as u64).to_le_bytes());
        out.extend_from_slice(&(words.len() as u64).to_le_bytes());
        out.extend_from_slice(&[0u8; 12]);
        out.extend_from_slice(base);
        out.extend_from_slice(added);
        for w in words {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }

    #[test]
    fn an_overlay_header_whose_counts_do_not_add_up_is_refused_not_wrapped() {
        let base = StringIndex::build(["a", "b", "c"]).unwrap().to_bytes();
        let msg = |b: &[u8]| inspect(b).unwrap_err().to_string();
        // Three keys, nothing added, four ids retired: the live count would pass below zero.
        assert!(msg(&ovl2(&base, 0, &[], &[0b1111])).contains("do not add up"));
        // More additions than the section could hold at four bytes each.
        assert!(msg(&ovl2(&base, u64::MAX, &[], &[])).contains("do not add up"));
        assert!(msg(&ovl2(&base, 1, &[], &[])).contains("do not add up"));
        // The same frame with consistent counts: one addition of one byte, one id retired.
        let i = inspect(&ovl2(&base, 1, &[1, 0, 0, 0, b'd'], &[0b1])).unwrap();
        assert_eq!(i.keys, Some(3));
    }

    #[test]
    fn a_nested_overlay_is_refused_rather_than_recursed_into() {
        let base = StringIndex::build(["a"]).unwrap().to_bytes();
        let msg = |b: &[u8]| inspect(b).unwrap_err().to_string();
        let inner = ovl2(&base, 0, &[], &[]);
        assert!(msg(&ovl2(&inner, 0, &[], &[])).contains("itself an overlay"));
        // Deep enough that recursing would have overflowed the stack instead of answering: one
        // 49-byte header per level, each claiming the rest of the blob as its base.
        let depth = 20_000u64;
        let mut blob = Vec::with_capacity(depth as usize * 49 + base.len());
        for i in 0..depth {
            let base_len = (depth - 1 - i) * 49 + base.len() as u64;
            blob.extend_from_slice(b"OVL2");
            blob.push(1);
            blob.extend_from_slice(&base_len.to_le_bytes());
            blob.extend_from_slice(&[0u8; 36]);
        }
        blob.extend_from_slice(&base);
        assert!(msg(&blob).contains("itself an overlay"));
    }

    #[test]
    fn retired_ids_are_counted_across_a_tombstone_section_larger_than_one_read() {
        let base = StringIndex::build(["a", "b", "c"]).unwrap().to_bytes();
        let mut words = vec![0u64; 20_001];
        words[0] = 0b1;
        words[20_000] = 1 << 63;
        let i = inspect(&ovl2(&base, 0, &[], &words)).unwrap();
        assert_eq!((i.keys, i.overlay.unwrap().retired), (Some(1), 2));
    }

    #[test]
    fn a_file_inspects_as_its_bytes_do() {
        let dir = std::env::temp_dir().join(format!("lexindex-inspect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.bix");
        let idx = StringIndex::build(keys()).unwrap();
        idx.save(&path).unwrap();
        assert_eq!(
            inspect_file(&path).unwrap(),
            inspect(&idx.to_bytes()).unwrap()
        );
        std::fs::write(&path, b"BMP9 too short").unwrap();
        assert!(
            inspect_file(&path)
                .unwrap_err()
                .to_string()
                .contains("truncated")
        );
        std::fs::write(&path, b"").unwrap();
        assert!(
            inspect_file(&path)
                .unwrap_err()
                .to_string()
                .contains("shorter than a magic")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_is_refused_says_why() {
        let msg = |b: &[u8]| inspect(b).unwrap_err().to_string();
        assert!(msg(b"BMP3 and whatever followed").contains("PerfectHashIndex::build"));
        assert!(msg(b"BCH5 and whatever followed").contains("CompactHashIndex::build_bits"));
        assert!(msg(b"nope").contains("unknown magic"));
        assert!(msg(b"BI").contains("shorter than a magic"));
        assert!(msg(b"").contains("shorter than a magic"));
        assert!(msg(b"BMP9 too short").contains("truncated"));
        assert!(msg(b"BIX4").contains("truncated"));
        // The hash blobs of 1.0 to 3.x are old, not corrupt, and the message says which.
        assert!(msg(b"BMP6 and whatever followed").contains("lexindex < 4.0"));
        assert!(msg(b"BCH6 and whatever followed").contains("lexindex < 4.0"));
        assert!(msg(b"BMP7 and whatever followed").contains("lexindex < 4.0"));
        assert!(msg(b"BCH7 and whatever followed").contains("lexindex < 4.0"));
        assert!(msg(b"BCL1 and whatever followed").contains("ClosedHashIndex::build"));
        // 4.x's are old too, and two of them have a way off and two only have their corpus.
        assert!(msg(b"BMP8 and whatever followed").contains("lexindex dump"));
        assert!(msg(b"BHD1 and whatever followed").contains("lexindex dump"));
        assert!(msg(b"BCH8 and whatever followed").contains("corpus"));
        assert!(msg(b"BCL2 and whatever followed").contains("corpus"));
        // A header whose lengths run past the end, whatever the checksums say.
        let mut lying = vec![0u8; 36];
        lying[..4].copy_from_slice(b"BMP9");
        lying[12..20].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(msg(&lying).contains("truncated"));
    }
}
