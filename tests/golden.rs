//! Blobs written by *published* lexindex versions, held to whatever this version promises about
//! them — that they still load and answer correctly, or that they are refused for a stated reason.
//!
//! Every other test in this repo builds an index and reads it back with the same code, so all of
//! them would keep passing if a dependency bump silently changed the `epserde` image embedded in an
//! MPH blob, or if a framing field moved. The files in `tests/data/` were written by 0.5.1, 0.7.0,
//! 0.8.0, 0.8.1 and 0.9.1 through their PyPI wheels (`local/gen_golden.py` regenerates them).
//!
//! 1.0 replaced the minimal perfect hash with one this crate owns, so every `BMP*` blob written
//! before it is unreadable — the crate that could decode the embedded image is no longer linked.
//! That is the promise now under test for `PerfectHashIndex`: refused, by a message that says the
//! blob is *old* rather than corrupt.
//!
//! Ids from the pre-1.0 minimal perfect hash were not reproducible across builds, so the
//! assertions are the invariants a correct load must satisfy — a bijection onto `[0, n)`, an exact
//! reverse where the index has one — rather than pinned id values. A blob that loaded but
//! deserialised to a different structure would fail them.
//!
//! 1.1 changed the perfect hash once more (`MPH2`, a different function over the same keys) and
//! re-encoded the key arena, and 2.0 replaced the key hash itself — the round it shipped with had
//! a two-word collision family on ordinary text — so the hash blobs 1.0 and 1.1 wrote are refused
//! by name like the pre-1.0 ones. 4.0 changed the perfect hash's seed geometry (`MPH3`), which
//! reads `MPH2` under its own, and replaced the key hash once more — branch-free over the key's length
//! classes, half the time on real words — so the 2.0 hash blobs (`BMP7`, `BCH7`, `BCL1`) are
//! refused by name as well, and the blobs 4.0 writes are both the read fixtures and the ones
//! pinned byte for byte. The standalone `MPH2` table fixture still parses: a table is keyed on
//! nothing but the hashes it was handed. 5.0 carried the key hash to 128 bits of state, so 4.x's
//! (`BMP8`, `BCH8`, `BCL2`, `BHD1`) are refused by name in their turn, each with its way off, and
//! `golden-5.0.0-*` are the read fixtures and the pinned bytes now.
//!
//! 5.0 also trains a dictionary's symbol table differently, in the same format, so a build no longer
//! writes what 4.x wrote, and the 4.x dictionaries stay beside the pins as the files a 5.0 reader
//! has to answer from.

use std::path::PathBuf;

/// Versions whose blobs are kept. `0.5.1` is the oldest still-accepted `StringIndex` format.
const VERSIONS: [&str; 5] = ["0.5.1", "0.7.0", "0.8.0", "0.8.1", "0.9.1"];

/// The versions whose hash blobs are refused on top of those: keyed on the hashes 2.0 and 4.0
/// replaced. 4.0's have a test of their own: their message has more to say.
#[cfg(feature = "mph")]
const HASH_VERSIONS_REFUSED: [&str; 3] = ["1.0.0", "1.1.0", "2.0.0"];

fn data(name: &str) -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data")).join(name)
}

/// The exact key set every blob was built from, in the order the generator wrote it.
fn keys() -> Vec<String> {
    let text = std::fs::read_to_string(data("golden-keys.txt")).expect("golden key list");
    let keys: Vec<String> = text.lines().map(str::to_owned).collect();
    assert_eq!(keys.len(), 1000);
    keys
}

/// Keys the blobs were *not* built from — same shape as the real ones, so a membership check has to
/// do more than notice they look odd.
fn non_members() -> Vec<String> {
    (0..1000).map(|i| format!("absent-{i:04}")).collect()
}

#[test]
fn string_index_blobs_from_every_published_version_load() {
    let keys = keys();
    let mut sorted = keys.clone();
    sorted.sort();
    sorted.dedup();

    for version in VERSIONS {
        let path = data(&format!("golden-{version}-string.bix"));
        let idx = lexindex::StringIndex::load(&path).unwrap_or_else(|e| panic!("{version}: {e}"));
        assert_eq!(idx.len(), sorted.len(), "{version}");
        // `StringIndex` ids *are* reproducible: the id of a key is its rank in sorted order.
        for (rank, key) in sorted.iter().enumerate() {
            let id = rank as u64;
            assert_eq!(idx.id(key), Some(id), "{version}: id({key:?})");
            assert_eq!(
                idx.key(id).as_deref(),
                Some(key.as_str()),
                "{version}: key({id})"
            );
        }
        for absent in non_members() {
            assert_eq!(
                idx.id(&absent),
                None,
                "{version}: {absent:?} is not a member"
            );
        }
        // Traversal on a loaded blob, not just point lookups: every hit a prefix scan reports has
        // to carry the id the point lookup gives.
        let hits = idx.prefix("ka");
        assert!(!hits.is_empty(), "{version}: the corpus has \"ka\" keys");
        for (key, id) in hits {
            assert_eq!(idx.id(&key), Some(id), "{version}: prefix hit {key:?}");
        }
    }
}

#[cfg(feature = "mph")]
mod mph {
    use super::{HASH_VERSIONS_REFUSED, VERSIONS, data, keys, non_members};

    /// The refusal has to be *legible*: someone with a five-year-old blob and a fresh lexindex
    /// gets one message, and it must tell them the file is old and rebuildable rather than send
    /// them looking for disk corruption. The 1.0 and 1.1 blobs are held to it too: loaded under
    /// 2.0's hash they would answer wrong ids, so the loader must not get that far.
    #[test]
    fn perfect_hash_blobs_from_every_published_version_are_refused_by_name() {
        for version in VERSIONS.iter().chain(HASH_VERSIONS_REFUSED.iter()) {
            let path = data(&format!("golden-{version}-perfect.bmp"));
            let err = match lexindex::PerfectHashIndex::load(&path) {
                Err(e) => e.to_string(),
                Ok(_) => panic!("{version}: a blob from before 4.0 was accepted"),
            };
            assert!(err.contains("lexindex < 4.0"), "{version}: {err}");
            assert!(err.contains("rebuild"), "{version}: {err}");
        }
    }

    /// A blob this version writes reloads exactly — and, because construction is deterministic
    /// since 1.0, reloads to the *same ids* a fresh build assigns.
    #[test]
    fn a_perfect_hash_blob_round_trips_exactly() {
        let keys = keys();
        let idx = lexindex::PerfectHashIndex::build(&keys).unwrap();
        let blob = idx.to_bytes().unwrap();
        assert_eq!(&blob[0..4], b"BMP9");
        let back = lexindex::PerfectHashIndex::from_bytes(&blob).expect("its own blob loads");
        for key in &keys {
            let id = idx.id(key).expect("member");
            assert_eq!(back.id(key), Some(id));
            assert_eq!(back.key(id), Some(key.as_str()));
        }
        for absent in non_members() {
            assert_eq!(back.id(&absent), None, "{absent:?} is not a member");
        }
    }

    /// Same as the perfect-hash refusal, and a shade stronger: this index stores no keys, so its
    /// old blobs cannot even be converted, and the message has to say so.
    #[test]
    fn compact_hash_blobs_from_every_published_version_are_refused_by_name() {
        for version in VERSIONS.iter().chain(HASH_VERSIONS_REFUSED.iter()) {
            let path = data(&format!("golden-{version}-compact.bch"));
            let err = match lexindex::CompactHashIndex::load(&path) {
                Err(e) => e.to_string(),
                Ok(_) => panic!("{version}: a blob from before 4.0 was accepted"),
            };
            assert!(err.contains("lexindex < 4.0"), "{version}: {err}");
            assert!(err.contains("rebuild"), "{version}: {err}");
        }
    }

    /// `CompactHashIndex` membership is probabilistic, so the assertions split: every member must
    /// be found (a false negative is impossible by construction), while non-members are held to the
    /// 8-bit table's false-positive rate with room to spare — 1 000 probes at 2^-8 expect ~4.
    #[test]
    fn a_compact_hash_blob_round_trips_exactly() {
        let keys = keys();
        let idx = lexindex::CompactHashIndex::build_bits(&keys, 8).unwrap();
        let blob = idx.to_bytes().unwrap();
        assert_eq!(&blob[0..4], b"BCH9");
        let back = lexindex::CompactHashIndex::from_bytes(&blob).expect("its own blob loads");
        assert_eq!(back.len(), keys.len());
        for key in &keys {
            assert!(back.contains(key), "false negative on {key:?}");
            assert_eq!(back.id(key), idx.id(key));
        }
        let false_positives = non_members().iter().filter(|k| back.contains(k)).count();
        assert!(
            false_positives <= 20,
            "{false_positives} of 1 000 non-members accepted at 8 fingerprint bits",
        );
    }

    /// The 1.0 formats pinned by their **bytes**, which nothing could do before this release: ids
    /// from the pre-1.0 minimal perfect hash were not reproducible across builds, so every earlier
    /// golden test could only assert invariants. Construction is deterministic now (1.0-03) and the
    /// key hash is fixed (1.0-04), so the whole blob is a constant and this test is the strongest
    /// statement available: a changed header field, a changed section order, a changed checksum
    /// function or a changed hash fails *here*, at the line that names the format, rather than in
    /// whatever loads a stale blob a year from now.
    ///
    /// These two files are also what seeds `parse_compact`/`parse_perfect`. A seed that still
    /// parses but no longer resembles what the writer emits is the failure mode 1.0 already hit
    /// once, and byte-identity is what rules it out.
    ///
    /// Each is named by the release whose writer first produced it, and only the current set is
    /// pinned this way: 1.1 re-encoded the key arena and replaced the perfect hash, 2.0 replaced
    /// the key hash, 4.0 the perfect hash's seed geometry and the key hash again, so the 1.0 and
    /// 1.1 files are the refused fixtures, the 2.0 files the read ones, and every hash blob here
    /// is 4.0's — the
    /// plain pair, the fingerprinted arena, the overflow arena and the `ClosedHashIndex` blob.
    ///
    /// Regenerating them, if a format or the hash is deliberately changed:
    /// `cargo run --release --manifest-path local/goldengen/Cargo.toml`.
    #[test]
    fn the_current_hash_blobs_are_byte_identical_to_a_fresh_build() {
        let keys = keys();
        let compact = lexindex::CompactHashIndex::build_bits(&keys, 8)
            .unwrap()
            .to_bytes()
            .unwrap();
        let perfect = lexindex::PerfectHashIndex::build(&keys)
            .unwrap()
            .to_bytes()
            .unwrap();
        let perfect_fp = lexindex::PerfectHashIndex::build_with_fingerprints(&keys)
            .unwrap()
            .to_bytes()
            .unwrap();
        let mut overflow_keys = keys.clone();
        overflow_keys.push("x".repeat(300));
        let perfect_overflow = lexindex::PerfectHashIndex::build(&overflow_keys)
            .unwrap()
            .to_bytes()
            .unwrap();
        let closed = lexindex::ClosedHashIndex::build(&keys).unwrap().to_bytes();

        for (name, magic, fresh) in [
            ("golden-5.0.0-compact.bch", &b"BCH9"[..], compact),
            ("golden-5.0.0-perfect.bmp", &b"BMP9"[..], perfect),
            ("golden-5.0.0-perfect-fp.bmp", &b"BMP9"[..], perfect_fp),
            (
                "golden-5.0.0-perfect-overflow.bmp",
                &b"BMP9"[..],
                perfect_overflow,
            ),
            ("golden-5.0.0-closed.bcl", &b"BCL3"[..], closed),
        ] {
            let path = data(name);
            let stored = std::fs::read(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(&fresh[..4], magic, "{name}");
            assert_eq!(
                stored.len(),
                fresh.len(),
                "{name} changed size; regenerate {}",
                path.display()
            );
            assert!(
                stored == fresh,
                "{name} changed; regenerate {}",
                path.display()
            );
        }
    }

    /// `BHD2`, pinned by its bytes like the hash blobs above and read back: the pinned
    /// dictionary blob is inside it byte for byte, every key answers its rank through the sidecar,
    /// and non-members are held to the 8-bit table's false-positive rate.
    #[test]
    fn the_hashed_dict_blob_is_byte_identical_to_a_fresh_build_and_answers_every_key() {
        let keys = keys();
        let mut sorted = keys.clone();
        sorted.sort();
        sorted.dedup();
        let dict = lexindex::DictIndex::build(&keys).unwrap();
        let fresh = lexindex::HashedDictIndex::from_dict(dict, 8)
            .unwrap()
            .to_bytes();
        let path = data("golden-5.0.0-hashed.bhd");
        let stored = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert_eq!(&fresh[..4], b"BHD2");
        assert!(
            stored == fresh,
            "golden-5.0.0-hashed.bhd changed; regenerate {}",
            path.display()
        );
        let dict_blob = std::fs::read(data("golden-5.0.0-dict.bdx")).unwrap();
        assert_eq!(&stored[48..48 + dict_blob.len()], &dict_blob[..]);
        let idx = lexindex::HashedDictIndex::load(&path).unwrap();
        assert_eq!((idx.len(), idx.fingerprint_bits()), (sorted.len(), 8));
        for (rank, key) in sorted.iter().enumerate() {
            assert_eq!(idx.id(key), Some(rank as u64), "{key:?}");
            assert_eq!(idx.id_unchecked(key), rank as u64, "{key:?}");
        }
        let false_positives = non_members().iter().filter(|k| idx.contains(k)).count();
        assert!(
            false_positives <= 20,
            "{false_positives} of 1 000 non-members accepted at 8 fingerprint bits",
        );
    }

    /// The refused fixtures must stay what they were: a `BMP5`, a `BMP6` and two `BCH6` — one
    /// with 1.0's `MPH1` inside, one with `MPH2` — and 2.0's `BMP7`, `BCH7` and `BCL1`, `MPH2`
    /// inside, so that the refusal tests above keep refusing the real thing and not a file
    /// someone regenerated by mistake.
    #[test]
    fn the_refused_fixtures_are_still_the_old_formats() {
        for (name, magic, mphf) in [
            ("golden-1.0.0-perfect.bmp", &b"BMP5"[..], &b"MPH1"[..]),
            ("golden-1.1.0-perfect.bmp", &b"BMP6"[..], &b"MPH2"[..]),
            ("golden-1.0.0-compact.bch", &b"BCH6"[..], &b"MPH1"[..]),
            ("golden-1.1.0-compact.bch", &b"BCH6"[..], &b"MPH2"[..]),
            ("golden-2.0.0-perfect.bmp", &b"BMP7"[..], &b"MPH2"[..]),
            ("golden-2.0.0-compact.bch", &b"BCH7"[..], &b"MPH2"[..]),
            ("golden-2.0.0-closed.bcl", &b"BCL1"[..], &b"MPH2"[..]),
            ("golden-4.0.0-perfect.bmp", &b"BMP8"[..], &b"MPH3"[..]),
            ("golden-4.0.0-perfect-fp.bmp", &b"BMP8"[..], &b"MPH3"[..]),
            (
                "golden-4.0.0-perfect-overflow.bmp",
                &b"BMP8"[..],
                &b"MPH3"[..],
            ),
            ("golden-4.0.0-compact.bch", &b"BCH8"[..], &b"MPH3"[..]),
            ("golden-4.0.0-closed.bcl", &b"BCL2"[..], &b"MPH3"[..]),
            ("golden-4.1.0-hashed.bhd", &b"BHD1"[..], &b"MPH3"[..]),
            (
                "golden-4.6.0-perfect-merged.bmp",
                &b"BMP8"[..],
                &b"MPH3"[..],
            ),
            (
                "golden-4.6.0-perfect-merged-fp.bmp",
                &b"BMP8"[..],
                &b"MPH3"[..],
            ),
            (
                "golden-4.5.3-overlay-perfect.ovl",
                &b"OVL2"[..],
                &b"BMP8"[..],
            ),
        ] {
            let stored = std::fs::read(data(name)).unwrap();
            assert_eq!(&stored[..4], magic, "{name}");
            assert!(
                stored.windows(4).any(|w| w == mphf),
                "{name}: no {mphf:?} inside"
            );
        }
    }

    /// The blobs 4.0 to 4.x really wrote, keyed on the hash 5.0 replaced: every loader and `inspect`
    /// name the way off, `lexindex dump | lexindex build` where the keys are in the blob and the
    /// corpus where they are not. A file that loaded here would answer wrong ids.
    #[test]
    fn the_4x_hash_blobs_are_refused_with_the_way_off() {
        fn says(what: &str, err: String, words: &[&str]) {
            assert!(err.contains("lexindex 4.x"), "{what}: {err}");
            for word in words {
                assert!(err.contains(word), "{what}: no {word:?} in {err}");
            }
        }
        let way_off = ["lexindex dump", "lexindex build"];
        let corpus = ["stores no keys", "corpus"];
        for name in [
            "golden-4.0.0-perfect.bmp",
            "golden-4.0.0-perfect-fp.bmp",
            "golden-4.0.0-perfect-overflow.bmp",
            "golden-4.6.0-perfect-merged.bmp",
            "golden-4.6.0-perfect-merged-fp.bmp",
        ] {
            let err = lexindex::PerfectHashIndex::load(data(name)).err();
            says(name, err.expect("refused").to_string(), &way_off);
            says(
                name,
                lexindex::inspect_file(data(name)).unwrap_err().to_string(),
                &way_off,
            );
        }
        // An overlay embeds its base, so one over a 4.x base is refused with it.
        let name = "golden-4.5.3-overlay-perfect.ovl";
        let blob = std::fs::read(data(name)).unwrap();
        let err =
            lexindex::Overlay::from_bytes_with(&blob, lexindex::PerfectHashIndex::from_bytes).err();
        says(name, err.expect("refused").to_string(), &way_off);
        let name = "golden-4.1.0-hashed.bhd";
        let err = lexindex::HashedDictIndex::load(data(name)).err();
        says(name, err.expect("refused").to_string(), &way_off);
        says(
            name,
            lexindex::inspect_file(data(name)).unwrap_err().to_string(),
            &way_off,
        );
        let name = "golden-4.0.0-compact.bch";
        let err = lexindex::CompactHashIndex::load(data(name)).err();
        says(name, err.expect("refused").to_string(), &corpus);
        says(
            name,
            lexindex::inspect_file(data(name)).unwrap_err().to_string(),
            &corpus,
        );
        let name = "golden-4.0.0-closed.bcl";
        let err = lexindex::ClosedHashIndex::load(data(name)).err();
        says(name, err.expect("refused").to_string(), &corpus);
        says(
            name,
            lexindex::inspect_file(data(name)).unwrap_err().to_string(),
            &corpus,
        );
    }

    /// The closed index's one refused fixture: 2.0's blob, keyed on the hash 4.0 replaced, and
    /// the message says so rather than calling it corrupt.
    #[test]
    fn the_2_0_closed_blob_is_refused_by_name() {
        let name = "golden-2.0.0-closed.bcl";
        let err = match lexindex::ClosedHashIndex::load(data(name)) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("{name}: a blob from before 4.0 was accepted"),
        };
        assert!(
            err.contains("lexindex < 4.0") && err.contains("rebuild"),
            "{err}"
        );
        let bytes = std::fs::read(data(name)).unwrap();
        assert!(lexindex::ClosedHashIndex::from_bytes(&bytes).is_err());
    }

    /// The closed index's blob: it loads, every golden key gets a distinct id below `n`, and so
    /// does every stranger -- the only promise this index makes, and the one byte-identity
    /// cannot state.
    #[test]
    fn the_closed_blob_loads_and_answers_every_key() {
        let keys = keys();
        let idx = lexindex::ClosedHashIndex::load(data("golden-5.0.0-closed.bcl")).unwrap();
        assert_eq!(idx.len(), keys.len());
        let mut seen = vec![false; keys.len()];
        for key in &keys {
            let id = idx.id(key) as usize;
            assert!(
                id < keys.len() && !std::mem::replace(&mut seen[id], true),
                "{key:?}: id {id} is not distinct"
            );
        }
        let singular: Vec<u32> = keys.iter().map(|k| idx.id(k)).collect();
        assert_eq!(idx.ids_of(&keys), singular);
        for stranger in non_members() {
            assert!((idx.id(&stranger) as usize) < keys.len(), "{stranger:?}");
        }
    }

    /// The zero-copy path against a real file on disk, not a buffer this process just wrote.
    #[cfg(feature = "mmap")]
    #[test]
    fn the_newest_blobs_also_load_zero_copy() {
        let keys = keys();
        // SAFETY: a committed blob, and nothing in this process writes to it while mapped.
        let string = unsafe { lexindex::StringIndex::load_mmap(data("golden-0.9.1-string.bix")) }
            .expect("mmap load");
        assert_eq!(string.len(), keys.len());
        for key in keys.iter().take(50) {
            assert!(string.id(key).is_some());
        }

        for name in ["golden-5.0.0-perfect.bmp", "golden-5.0.0-perfect-fp.bmp"] {
            // SAFETY: as above.
            let perfect = unsafe { lexindex::PerfectHashIndex::load_mmap(data(name)) }
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(perfect.len(), keys.len(), "{name}");
            assert_eq!(
                perfect.has_fingerprints(),
                name.ends_with("-fp.bmp"),
                "{name}"
            );
            for key in keys.iter().take(50) {
                let id = perfect.id(key).unwrap_or_else(|| panic!("{name}: {key:?}"));
                assert_eq!(perfect.key(id), Some(key.as_str()), "{name}");
                assert_eq!(perfect.id(&format!("{key}~")), None, "{name}");
            }
        }
    }

    /// The arena with an overflow entry: the same 1000 keys plus one of 300 bytes, which puts
    /// its block's offsets behind the data instead of widening every block. It maps zero-copy,
    /// every key answers, and the long one reads back whole.
    #[cfg(feature = "mmap")]
    #[test]
    fn the_overflow_blob_loads_zero_copy_and_reads_its_long_key() {
        let keys = keys();
        let long = "x".repeat(300);
        let path = data("golden-5.0.0-perfect-overflow.bmp");
        // SAFETY: a committed blob, and nothing in this process writes to it while mapped.
        let perfect = unsafe { lexindex::PerfectHashIndex::load_mmap(path) }.unwrap();
        assert_eq!(perfect.len(), keys.len() + 1);
        assert!(!perfect.has_fingerprints());
        for key in keys.iter().chain(std::iter::once(&long)) {
            let id = perfect.id(key).unwrap_or_else(|| panic!("{key:?}"));
            assert_eq!(perfect.key(id), Some(key.as_str()));
            assert_eq!(perfect.id(&format!("{key}~")), None);
        }
    }

    /// The keys of 4.6's merged blobs. The golden keys above do not overlap enough to merge, so
    /// these do: multiples of 7, a hundred multibyte keys, and one key of 160 bytes whose length
    /// escapes to the overflow table.
    fn merged_keys() -> Vec<String> {
        let mut keys: Vec<String> = (0..900u32).map(|i| (i * 7).to_string()).collect();
        keys.extend((0..100u32).map(|i| format!("中{}é", i * 3)));
        keys.push("🎉".repeat(40));
        keys
    }

    const MERGED: [&str; 2] = [
        "golden-5.0.0-perfect-merged.bmp",
        "golden-5.0.0-perfect-merged-fp.bmp",
    ];

    fn check_merged(name: &str, perfect: &lexindex::PerfectHashIndex) {
        let keys = merged_keys();
        assert_eq!(perfect.len(), keys.len(), "{name}");
        assert_eq!(perfect.has_fingerprints(), name.ends_with("-fp.bmp"));
        for key in &keys {
            let id = perfect.id(key).unwrap_or_else(|| panic!("{name}: {key:?}"));
            assert_eq!(perfect.key(id), Some(key.as_str()), "{name}");
            assert_eq!(perfect.id(&format!("{key}~")), None, "{name}");
        }
        // Pieces of members, which the superstring holds without their being keys.
        for miss in ["中3", "3é", "71", "715", "🎉"] {
            assert!(!keys.iter().any(|k| k == miss), "{miss:?} is a member");
            assert_eq!(perfect.id(miss), None, "{name}: {miss:?}");
        }
    }

    /// 4.6's merged arena, pinned by its bytes with and without fingerprints: the greedy merge's
    /// order and its tie-breaking are part of the format, and a change to either shows up here
    /// before it reaches a reader. Both blobs carry an overflow table (tags `0x53` and `0xD3`).
    ///
    /// Regenerating them, if the format is deliberately changed: write the two fresh builds below
    /// to these paths.
    #[test]
    fn the_merged_hash_blobs_are_byte_identical_to_a_fresh_build() {
        let keys = merged_keys();
        let plain = lexindex::PerfectHashIndex::build(&keys).unwrap();
        let fingerprinted = lexindex::PerfectHashIndex::build_with_fingerprints(&keys).unwrap();
        for (name, fresh, tag) in [
            (MERGED[0], plain.to_bytes().unwrap(), 0x53),
            (MERGED[1], fingerprinted.to_bytes().unwrap(), 0xD3),
        ] {
            let path = data(name);
            let stored = std::fs::read(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
            let mph_len = u64::from_le_bytes(stored[12..20].try_into().unwrap()) as usize;
            assert_eq!(stored[36 + mph_len + 8], tag, "{name}");
            assert!(
                stored == fresh,
                "{name} changed; regenerate {}",
                path.display()
            );
            check_merged(
                name,
                &lexindex::PerfectHashIndex::from_bytes(&stored).unwrap(),
            );
        }
    }

    /// The merged arenas mapped from disk: the loader's one pass over the entries accepts them,
    /// and every key answers.
    #[cfg(feature = "mmap")]
    #[test]
    fn the_merged_blobs_load_zero_copy() {
        for name in MERGED {
            // SAFETY: a committed blob, and nothing in this process writes to it while mapped.
            let perfect = unsafe { lexindex::PerfectHashIndex::load_mmap(data(name)) }
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            check_merged(name, &perfect);
        }
    }

    /// The golden keys and 64 keys of 104 bytes that share all 128 bits of the own hash — the
    /// zero-factor family `src/hash.rs` pins — so the side table holds one run of 63 beside the
    /// slot of its least key, which a lookup bisects.
    fn run_keys() -> Vec<String> {
        let mut keys = keys();
        keys.extend((0..64).map(|i| {
            format!(
                "https://00089066.example.com/abcHtUToJGz{i:08}\
                 /and/fifty-six/more/bytes/of/an/ordinary/looking/path/xy"
            )
        }));
        keys
    }

    const SORTED: lexindex::PerfectHashOptions = lexindex::PerfectHashOptions::new()
        .with_sorted_ids(true)
        .with_hash(lexindex::HashRevision::Own);

    /// A golden blob's file, its keys and the options it was built with.
    type Pinned = (
        &'static str,
        fn() -> Vec<String>,
        lexindex::PerfectHashOptions,
    );

    /// `BMPA`, each with what it pins: sorted ids in a blocked arena and in a merged one with
    /// fingerprints, sorted ids under the shared hash, the own hash with slot ids, and a run.
    const REVISION: [Pinned; 5] = [
        ("golden-5.2.0-perfect-ranked.bmp", keys, SORTED),
        (
            "golden-5.2.0-perfect-ranked-merged-fp.bmp",
            merged_keys,
            SORTED.with_fingerprints(true),
        ),
        (
            "golden-5.2.0-perfect-ranked-shared.bmp",
            keys,
            SORTED.with_hash(lexindex::HashRevision::Shared),
        ),
        (
            "golden-5.2.0-perfect-own.bmp",
            keys,
            lexindex::PerfectHashOptions::new().with_hash(lexindex::HashRevision::Own),
        ),
        (
            "golden-5.2.0-perfect-run.bmp",
            run_keys,
            SORTED.with_key_lookup(false),
        ),
    ];

    fn check_revision(
        name: &str,
        keys: &[String],
        options: lexindex::PerfectHashOptions,
        perfect: &lexindex::PerfectHashIndex,
    ) {
        let mut sorted: Vec<&str> = keys.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        assert_eq!(perfect.len(), sorted.len(), "{name}");
        let reported = if options.sorted_ids {
            options
        } else {
            options.with_key_lookup(true)
        };
        assert_eq!(perfect.options(), reported, "{name}");
        for (rank, key) in sorted.iter().enumerate() {
            let id = perfect.id(key).unwrap_or_else(|| panic!("{name}: {key:?}"));
            if options.sorted_ids {
                assert_eq!(id as usize, rank, "{name}: {key:?}");
            }
            let back = (!options.sorted_ids || options.key_lookup).then_some(*key);
            assert_eq!(perfect.key(id), back, "{name}");
        }
        for key in super::non_members() {
            assert_eq!(perfect.id(&key), None, "{name}: {key:?}");
        }
    }

    /// 5.2's revision pinned by its bytes, as the 5.0 set above is, and read back every way it
    /// loads: the run's order, the rank width and the rank → slot table are format, and a change
    /// to any shows up here before it reaches a reader. The test Miri runs on s390x and i686,
    /// where the blob is big-endian or 32-bit and the build is the same bytes.
    ///
    /// Regenerating them, if the format is deliberately changed: write the fresh builds below to
    /// these paths.
    #[test]
    fn the_revision_blobs_are_byte_identical_to_a_fresh_build_and_answer_every_key() {
        for (name, keys, options) in REVISION {
            let keys = keys();
            let fresh = lexindex::PerfectHashIndex::build_with_options(&keys, options)
                .unwrap()
                .to_bytes()
                .unwrap();
            let path = data(name);
            let stored = std::fs::read(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(&stored[..4], b"BMPA", "{name}");
            assert!(
                stored == fresh,
                "{name} changed; regenerate {}",
                path.display()
            );
            let loaded = lexindex::PerfectHashIndex::from_bytes(&stored).unwrap();
            check_revision(name, &keys, options, &loaded);
        }
    }

    /// The revision blobs read from disk, whole and mapped.
    #[cfg(feature = "mmap")]
    #[test]
    fn the_revision_blobs_load_from_disk_and_zero_copy() {
        for (name, keys, options) in REVISION {
            let keys = keys();
            let loaded = lexindex::PerfectHashIndex::load(data(name)).unwrap();
            check_revision(name, &keys, options, &loaded);
            // SAFETY: a committed blob, and nothing in this process writes to it while mapped.
            let mapped = unsafe { lexindex::PerfectHashIndex::load_mmap(data(name)) }
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            check_revision(name, &keys, options, &mapped);
        }
    }
}

/// The fuzz targets in `fuzz/` are seeded from these same files, and a target that rejected every
/// seed on its first branch would explore nothing while still reporting "no crashes". This asserts
/// the shims they call actually accept a real blob, so the seed corpus is worth something.
///
/// **The `0.9.1` blobs stopped being seeds when 1.0 changed the backend.** They are refused on the
/// magic now, one branch in, which is exactly the failure this test exists to catch — and it did not
/// catch it, because nothing in CI built the `fuzzing` feature. Both are fixed here: the seeds are
/// current, and `ci.yml` runs this test.
/// The bounds a random mutation of the hash blobs almost never reaches: each remap entry set to a
/// boundary value in turn, and every field overwritten with one. Each copy is refused, or answers
/// inside `[0, n)`, never a panic.
#[cfg(all(feature = "fuzzing", feature = "mph"))]
#[test]
fn a_remap_entry_or_a_field_at_a_boundary_is_refused_or_stays_in_the_image() {
    let remapped: Vec<String> = (0..2000).map(|i| format!("boundary-{i}")).collect();
    let small: Vec<String> = (0..24).map(|i| format!("k{i}")).collect();
    let runs = lexindex::fuzzing::hash_boundaries(&remapped, &small);
    for (kind, (remaps, overwrites)) in ["perfect", "compact", "closed"].iter().zip(runs) {
        assert!(remaps > 0, "{kind}: the build has no remap entry to set");
        assert!(overwrites > 0, "{kind}");
    }
}

#[cfg(all(feature = "fuzzing", feature = "mph"))]
#[test]
fn the_fuzz_shims_accept_a_real_blob() {
    let compact = std::fs::read(data("golden-5.0.0-compact.bch")).unwrap();
    let perfect = std::fs::read(data("golden-5.0.0-perfect.bmp")).unwrap();
    for verify in [false, true] {
        assert!(
            lexindex::fuzzing::parse_compact_frame(&compact, verify),
            "compact frame rejected (verify={verify})"
        );
        assert!(
            lexindex::fuzzing::parse_perfect_frame(&perfect, verify),
            "perfect frame rejected (verify={verify})"
        );
    }
    assert!(!lexindex::fuzzing::parse_compact_frame(&perfect, true));
    assert!(!lexindex::fuzzing::parse_perfect_frame(&compact, true));
    assert!(lexindex::fuzzing::inspect(&compact) && lexindex::fuzzing::inspect(&perfect));
    // 5.2's revision seeds the same target, which loads and queries what parses.
    for name in [
        "golden-5.0.0-perfect.bmp",
        "golden-5.2.0-perfect-ranked.bmp",
        "golden-5.2.0-perfect-ranked-merged-fp.bmp",
        "golden-5.2.0-perfect-ranked-shared.bmp",
        "golden-5.2.0-perfect-own.bmp",
        "golden-5.2.0-perfect-run.bmp",
    ] {
        let blob = std::fs::read(data(name)).unwrap();
        for verify in [false, true] {
            assert!(
                lexindex::fuzzing::parse_perfect_frame(&blob, verify),
                "{name}"
            );
        }
        assert!(lexindex::fuzzing::load_perfect(&blob), "{name}");
    }

    // The 1.0 and 1.1 pairs stopped being seeds when 2.0 replaced the key hash: refused at the
    // magic, one branch in, like the 0.9.1 blob below.
    for name in [
        "golden-1.0.0-perfect.bmp",
        "golden-1.1.0-perfect.bmp",
        "golden-1.0.0-compact.bch",
        "golden-1.1.0-compact.bch",
    ] {
        let blob = std::fs::read(data(name)).unwrap();
        assert!(
            !lexindex::fuzzing::parse_perfect_frame(&blob, false),
            "{name}"
        );
        assert!(
            !lexindex::fuzzing::parse_compact_frame(&blob, false),
            "{name}"
        );
    }
    // The 4.0 hash blobs, `MPH3` inside, through the same targets: the fingerprinted arena and
    // the one with an overflow table behind its data among them. 4.6's merged arenas seed the
    // superstring loader the same way.
    for name in [
        "golden-5.0.0-perfect.bmp",
        "golden-5.0.0-perfect-fp.bmp",
        "golden-5.0.0-perfect-overflow.bmp",
        "golden-5.0.0-perfect-merged.bmp",
        "golden-5.0.0-perfect-merged-fp.bmp",
    ] {
        let blob = std::fs::read(data(name)).unwrap();
        assert!(
            lexindex::fuzzing::parse_perfect_frame(&blob, true),
            "{name}"
        );
    }
    let blob = std::fs::read(data("golden-5.0.0-compact.bch")).unwrap();
    assert!(lexindex::fuzzing::parse_compact_frame(&blob, true));
    let blob = std::fs::read(data("golden-5.0.0-closed.bcl")).unwrap();
    assert!(lexindex::fuzzing::parse_closed_frame(&blob));

    // The three hash blobs loaded and queried by their targets, every perfect-hash layout among
    // them, and each refused by the others' shims.
    for name in [
        "golden-5.0.0-perfect.bmp",
        "golden-5.0.0-perfect-fp.bmp",
        "golden-5.0.0-perfect-overflow.bmp",
        "golden-5.0.0-perfect-merged.bmp",
        "golden-5.0.0-perfect-merged-fp.bmp",
    ] {
        let blob = std::fs::read(data(name)).unwrap();
        assert!(lexindex::fuzzing::load_perfect(&blob), "{name}");
    }
    assert!(lexindex::fuzzing::load_compact(&compact));
    assert!(lexindex::fuzzing::load_closed(&blob));
    assert!(!lexindex::fuzzing::load_perfect(&compact));
    assert!(!lexindex::fuzzing::load_compact(&perfect));
    assert!(!lexindex::fuzzing::load_closed(&perfect));

    // The closed index's blob, through its own target; the other hash blobs are refused at the
    // magic, and its blob at theirs.
    let closed = std::fs::read(data("golden-5.0.0-closed.bcl")).unwrap();
    assert!(lexindex::fuzzing::parse_closed_frame(&closed));
    assert!(!lexindex::fuzzing::parse_closed_frame(&compact));
    assert!(!lexindex::fuzzing::parse_closed_frame(&perfect));
    assert!(!lexindex::fuzzing::parse_compact_frame(&closed, true));
    assert!(!lexindex::fuzzing::parse_perfect_frame(&closed, true));

    // The dictionary blob, through its own target -- loaded and queried -- and refused by the
    // framing parsers, as their blobs are by it. The `BDX1` file stays a seed as well: it is
    // refused at the magic now, which is a path a mutation can still reach.
    let dict = std::fs::read(data("golden-4.0.0-dict.bdx")).unwrap();
    assert!(lexindex::fuzzing::load_dict(&dict));
    let coded = std::fs::read(data("golden-4.3.0-dict.bdx")).unwrap();
    assert!(lexindex::fuzzing::load_dict(&coded));
    assert!(lexindex::fuzzing::inspect(&coded));
    assert!(!lexindex::fuzzing::load_dict(&closed));
    assert!(!lexindex::fuzzing::parse_closed_frame(&dict));
    for old in ["golden-2.0.0-dict.bdx", "golden-2.2.0-dict.bdx"] {
        assert!(!lexindex::fuzzing::load_dict(
            &std::fs::read(data(old)).unwrap()
        ));
    }

    // The hashed dictionary through its own target, and refused by the dictionary's, as that
    // blob is by it: the dictionary inside is only reached through the sidecar's framing.
    let hashed = std::fs::read(data("golden-5.0.0-hashed.bhd")).unwrap();
    assert!(lexindex::fuzzing::load_hashed_dict(&hashed));
    assert!(lexindex::fuzzing::inspect(&hashed));
    assert!(!lexindex::fuzzing::load_hashed_dict(&dict));
    assert!(!lexindex::fuzzing::load_dict(&hashed));

    // The double array through its own target -- loaded both ways and queried from its own
    // characters -- and refused by the dictionaries', as their blobs are by it.
    let double_array = std::fs::read(data("golden-4.5.0-double-array.bda")).unwrap();
    assert!(lexindex::fuzzing::load_double_array(&double_array));
    assert!(lexindex::fuzzing::inspect(&double_array));
    assert!(!lexindex::fuzzing::load_double_array(&dict));
    assert!(!lexindex::fuzzing::load_double_array(&hashed));
    assert!(!lexindex::fuzzing::load_dict(&double_array));
    assert!(!lexindex::fuzzing::load_hashed_dict(&double_array));

    // The overlay seeds, through both of their targets: the frame-only one and the one that also
    // parses the embedded base. `OVL1` matters as much as `OVL2` here -- it is the format without
    // checksums, so it is the one a mutation can still reach the framing through.
    for name in ["golden-1.0.0-overlay.ovl", "golden-0.12.0-overlay.ovl"] {
        let blob = std::fs::read(data(name)).unwrap();
        assert!(
            lexindex::fuzzing::parse_overlay_frame(&blob),
            "{name}: overlay frame rejected"
        );
        assert!(
            lexindex::fuzzing::parse_overlay_untrusted(&blob),
            "{name}: overlay with an untrusted base rejected"
        );
    }

    // The 2.0 hash blobs are refused at the magic too -- one branch in, worth nothing as seeds.
    for name in [
        "golden-2.0.0-perfect.bmp",
        "golden-2.0.0-perfect-fp.bmp",
        "golden-2.0.0-perfect-overflow.bmp",
    ] {
        let blob = std::fs::read(data(name)).unwrap();
        assert!(
            !lexindex::fuzzing::parse_perfect_frame(&blob, false),
            "{name}"
        );
    }
    let blob = std::fs::read(data("golden-2.0.0-compact.bch")).unwrap();
    assert!(!lexindex::fuzzing::parse_compact_frame(&blob, false));
    let blob = std::fs::read(data("golden-2.0.0-closed.bcl")).unwrap();
    assert!(!lexindex::fuzzing::parse_closed_frame(&blob));

    // A pre-1.0 blob is refused at the magic, so it is worth nothing as a seed. Pinned so that the
    // seeds cannot silently go stale again the next time a format changes.
    let old = std::fs::read(data("golden-0.9.1-compact.bch")).unwrap();
    assert!(!lexindex::fuzzing::parse_compact_frame(&old, false));

    // The standalone MPH seeds, one per readable format. `parse_mphf` starts inside the format
    // the other two only reach behind their own header, so without these files its target would
    // have nothing to mutate: each header is a handful of scalars, a checksum and a length
    // identity, and no blob written for another format gets past the magic.
    for (name, magic) in [
        ("golden-1.0.0-mphf.bin", &b"MPH1"[..]),
        ("golden-1.1.0-mphf.bin", &b"MPH2"[..]),
        ("golden-2.0.0-mphf.bin", &b"MPH2"[..]),
        ("golden-4.0.0-mphf.bin", &b"MPH3"[..]),
        ("golden-5.0.0-mphf.bin", &b"MPH3"[..]),
    ] {
        let mphf = std::fs::read(data(name)).unwrap();
        assert_eq!(&mphf[..4], magic, "{name}");
        assert!(
            lexindex::fuzzing::parse_mphf(&mphf),
            "{name}: MPH seed rejected"
        );
    }
    assert!(!lexindex::fuzzing::parse_mphf(&compact));
    assert!(!lexindex::fuzzing::parse_mphf(&perfect));
}

/// The build target reads the same seeds as keys, one a line, after a byte of options and up to
/// 4 KiB: every file spells some key set, and `golden-keys.txt` is a real one, the lines of its
/// first 4 KiB, here under each of the four families the top two bits of that byte pick. A seed
/// the oracle disagrees with fails here before a fuzzer reports it.
#[cfg(all(feature = "fuzzing", feature = "mph"))]
#[test]
fn the_build_target_holds_every_seed_to_its_oracle() {
    let dir = data("");
    let mut seeds = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        assert!(lexindex::fuzzing::build_differential(&bytes) > 0);
        seeds += 1;
    }
    assert!(seeds > 60, "{seeds} seeds in {}", dir.display());
    let mut golden = std::fs::read(data("golden-keys.txt")).unwrap();
    let lines = golden[1..4096].iter().filter(|&&b| b == b'\n').count() + 1;
    for family in [0x00, 0x40, 0x80, 0xc0] {
        golden[0] = family;
        assert_eq!(lexindex::fuzzing::build_differential(&golden), lines);
    }
}

/// The overlay format `0.12.0` published, and the one `1.0` writes. Their base is a `StringIndex`,
/// whose ids are a key's rank in sorted order, so unlike the MPH blobs these can be asserted exactly
/// rather than by invariant.
///
/// The overlay is also the one pre-1.0 blob this version still reads: `OVL1`'s parser never went
/// away, and a `StringIndex` base is a format 1.0 can still open. What `OVL1` cannot have is either
/// checksum, so the two files below are checked for different things — this one for loading at all,
/// the `1.0` one for its exact bytes.
///
/// Both are seeds the `parse_overlay` fuzz target needs: reaching a magic, a base blob whose length
/// agrees with the file, and (for `OVL2`) two checksums by chance is hopeless, so without them the
/// fuzzer would only ever exercise the rejection paths.
#[test]
fn the_overlay_blob_from_0_12_0_still_loads() {
    let keys = keys();
    let mut sorted = keys.clone();
    sorted.sort();
    sorted.dedup();

    let path = data("golden-0.12.0-overlay.ovl");
    let blob = std::fs::read(&path).expect("golden overlay blob");
    assert_eq!(&blob[..4], b"OVL1", "the legacy fixture must stay legacy");
    let ov = lexindex::Overlay::from_bytes_with(&blob, lexindex::StringIndex::from_bytes)
        .expect("0.12.0 overlay blob loads");

    // Three added, three removed: the count is unchanged, the membership is not.
    assert_eq!(ov.len(), sorted.len());
    assert_eq!(ov.id_space(), sorted.len() as u64 + 3);

    for removed in &sorted[..3] {
        assert_eq!(
            ov.id(removed),
            None,
            "removed key {removed:?} is still live"
        );
    }
    for (rank, key) in sorted.iter().enumerate().skip(3) {
        let id = rank as u64;
        assert_eq!(ov.id(key), Some(id), "id({key:?})");
        assert_eq!(ov.key(id).as_deref(), Some(key.as_str()), "key({id})");
    }
    for (i, added) in ["absent-0000", "absent-0001", "absent-0002"]
        .iter()
        .enumerate()
    {
        let id = sorted.len() as u64 + i as u64;
        assert_eq!(ov.id(added), Some(id), "id({added:?})");
        assert_eq!(ov.key(id).as_deref(), Some(*added), "key({id})");
    }
}

/// The `1.0` overlay format, pinned by its bytes rather than by what a load produces.
///
/// `StringIndex` construction is deterministic and so is `Overlay::to_bytes`, so a fresh build over
/// the same keys and edits must reproduce this file exactly. That makes it a check on the format
/// itself: a changed section order, a changed header field, or a changed checksum function fails
/// here rather than in whatever loads a stale blob a year from now. Nothing in the file depends on
/// the MPH key hash — the base is an FST and the two checksums live in `blob` — so the hash upgrade
/// still to come in this release does not touch it.
///
/// Regenerating it, if the format is deliberately changed: write `fresh` to the path below.
#[test]
fn the_1_0_overlay_blob_is_byte_identical_to_a_fresh_build() {
    let mut sorted = keys();
    sorted.sort();
    sorted.dedup();

    let mut ov = lexindex::Overlay::new(lexindex::StringIndex::build(&sorted).unwrap());
    for added in ["absent-0000", "absent-0001", "absent-0002"] {
        ov.add(added);
    }
    for removed in &sorted[..3] {
        assert!(ov.remove(removed));
    }
    let fresh = ov.to_bytes().unwrap();

    let path = data("golden-1.0.0-overlay.ovl");
    let stored = std::fs::read(&path).expect("golden overlay blob");
    assert_eq!(&stored[..4], b"OVL2");
    assert_eq!(
        stored.len(),
        fresh.len(),
        "the 1.0 overlay format changed size; regenerate {}",
        path.display()
    );
    assert!(
        stored == fresh,
        "the 1.0 overlay format changed; regenerate {}",
        path.display()
    );

    let back = lexindex::Overlay::from_bytes_with(&stored, lexindex::StringIndex::from_bytes)
        .expect("the committed blob loads");
    assert_eq!(back.len(), sorted.len());
    assert_eq!(back.id_space(), sorted.len() as u64 + 3);
    for removed in &sorted[..3] {
        assert_eq!(back.id(removed), None, "{removed:?} is still live");
    }
    for (rank, key) in sorted.iter().enumerate().skip(3) {
        assert_eq!(back.id(key), Some(rank as u64), "id({key:?})");
    }
}

/// A blob that `from_bytes` panics on and `from_untrusted_bytes` refuses.
///
/// `SECURITY.md` states the one exception to "arbitrary bytes get an `Err`": the ordered loader
/// can panic instead, because `fst`'s node decoder is safe Rust but not total and the checksum in
/// front of it is public, so bytes crafted to carry a matching one reach an invalid body. That
/// sentence was written from a fuzz run; this is the specimen, kept so the claim stays a measured
/// fact rather than a recollection. libFuzzer found it against `StringIndex::from_bytes` and could
/// not minimise it below 111 bytes.
///
/// The pair of assertions is the point. The first pins the gap the security policy documents, and
/// fails the day `fst` gains a total decoder — which is a fix, and should be noticed as one. The
/// second is the contract [`StringIndex::from_untrusted_bytes`] exists to provide, checked on a
/// real crafted blob rather than on bytes invented to be rejected.
/// A transducer `fst`'s decoder cannot read without leaving the blob, refused by the bounds check
/// that runs *before* the decoder rather than by the `catch_unwind` behind it.
///
/// The distinction is the whole of the guarantee. A caught panic is still a panic: under
/// `panic = "abort"` -- an embedded profile, a size-tuned wasm build -- there is nothing to catch
/// it with, and the loader that exists to contain a hostile blob would abort the process instead.
/// So the assertion is not that these are refused, which they were before, but *how*: with a
/// structural error, from a walk that never handed `fst` an address it could not decode.
///
/// `unfitting-4.0.0-string.bix` came out of `local/fuzz-abort.sh` in its first seconds and is 40
/// bytes: a node whose packed sizes claim more bytes than sit below it, so `fst` computes the
/// address of its transition by subtracting past zero.
#[test]
fn the_untrusted_loader_refuses_a_bad_transducer_before_the_decoder_sees_it() {
    for name in ["panicking-1.0.0-string.bix", "unfitting-4.0.0-string.bix"] {
        let bytes = std::fs::read(data(name)).expect("the specimen");
        let Err(err) = lexindex::StringIndex::from_untrusted_bytes(&bytes) else {
            panic!("{name} loaded");
        };
        let err = err.to_string();
        assert!(err.contains("fst node"), "{name}: {err}");
        assert!(
            !err.contains("panicked"),
            "{name}: the decoder was reached and panicked: {err}"
        );
    }
}

#[test]
fn the_untrusted_loader_refuses_the_blob_the_owned_one_panics_on() {
    let bytes = std::fs::read(data("panicking-1.0.0-string.bix")).expect("the panic specimen");
    assert_eq!(bytes.len(), 111);

    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let owned = std::panic::catch_unwind(|| lexindex::StringIndex::from_bytes(&bytes));
    std::panic::set_hook(hook);
    assert!(
        owned.is_err(),
        "from_bytes no longer panics on this blob -- if fst's decoder became total, \
         SECURITY.md and the from_bytes docstring both need their exception removed"
    );

    assert!(matches!(
        lexindex::StringIndex::from_untrusted_bytes(&bytes),
        Err(lexindex::IndexError::Format(_))
    ));
    // The path forms are the same check over the file and over a mapping of it.
    assert!(matches!(
        lexindex::StringIndex::load_untrusted(data("panicking-1.0.0-string.bix")),
        Err(lexindex::IndexError::Format(_))
    ));
    #[cfg(feature = "mmap")]
    {
        // SAFETY: committed test data; nothing writes it while the map is alive.
        let mapped = unsafe {
            lexindex::StringIndex::load_mmap_untrusted(data("panicking-1.0.0-string.bix"))
        };
        assert!(matches!(mapped, Err(lexindex::IndexError::Format(_))));
    }
}

/// The dictionary blob of 2.0, pinned byte for byte like the hash blobs: the symbol table is
/// trained deterministically and the layout has no seed, so a fresh build over the golden keys
/// is the file. It loads, answers every key with its rank and every stranger with `None`, and
/// gives every key back in order.
/// `BDX1` and `BDX2` held the same keys in shapes this version cannot read: the first put an
/// entry's header immediately before its suffix and had no microblocks, the second spent a byte on
/// every entry's header where this one codes a whole shard at once. Each refusal has to say what
/// wrote the blob and that the fix is to rebuild -- the same promise the hash blobs are held to
/// above.
#[test]
fn an_older_dictionary_blob_is_refused_by_name() {
    for (name, magic, wrote) in [
        ("golden-2.0.0-dict.bdx", &b"BDX1"[..], "lexindex 2.0 or 2.1"),
        ("golden-2.2.0-dict.bdx", &b"BDX2"[..], "lexindex 2.2 or 3.x"),
    ] {
        let path = data(name);
        let stored = std::fs::read(&path).unwrap();
        assert_eq!(&stored[..4], magic, "{name} was regenerated");
        let err = match lexindex::DictIndex::load(&path) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("{name} was accepted"),
        };
        assert!(err.contains(wrote), "{err}");
        assert!(err.contains("rebuild"), "{err}");
        assert!(lexindex::DictIndex::from_bytes(&stored).is_err());
    }
}

#[test]
fn the_dict_blob_is_byte_identical_to_a_fresh_build_and_answers_every_key() {
    let keys = keys();
    let mut sorted = keys.clone();
    sorted.sort();
    sorted.dedup();
    let fresh = lexindex::DictIndex::build(&keys).unwrap().to_bytes();
    let path = data("golden-5.0.0-dict.bdx");
    let stored = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(&fresh[..4], b"BDX3");
    assert!(
        stored == fresh,
        "golden-5.0.0-dict.bdx changed; regenerate {}",
        path.display()
    );
    for name in ["golden-5.0.0-dict.bdx", "golden-4.0.0-dict.bdx"] {
        let idx = lexindex::DictIndex::load(data(name)).unwrap();
        assert_eq!(idx.len(), sorted.len());
        for (rank, key) in sorted.iter().enumerate() {
            assert_eq!(idx.id(key), Some(rank as u64), "{name}: {key:?}");
            assert_eq!(
                idx.key(rank as u64).as_deref(),
                Some(key.as_str()),
                "{name}: {rank}"
            );
        }
        for stranger in non_members() {
            assert_eq!(idx.id(&stranger), None, "{name}: {stranger:?}");
        }
        let walked: Vec<String> = idx.iter().map(|(k, _)| k).collect();
        assert_eq!(walked, sorted, "{name}");
    }
}

/// The keys of `golden-5.0.0-dict-coded.bdx` and `golden-4.3.0-dict.bdx`: Russian words, Chinese words and a third of
/// them with a number, from a fixed generator. A corpus a build spells in a character code — the
/// letters and the most frequent ideographs a byte each, the rest two — which the golden keys,
/// ASCII but for four, are not.
fn coded_keys() -> Vec<String> {
    let mut x = 7u32;
    let mut next = |m: u32| {
        x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (x >> 16) % m
    };
    (0..2000)
        .map(|i| {
            let (base, span, len) = match i % 2 {
                0 => (0x430, 32, 3 + next(6)),
                _ => (0x4E00, 110, 2 + next(3)),
            };
            let mut key: String = (0..len)
                .map(|_| char::from_u32(base + next(span)).unwrap())
                .collect();
            if i % 3 == 0 {
                key.push('-');
                key.push_str(&next(1000).to_string());
            }
            key
        })
        .collect()
}

/// The first blob written in a character code, pinned like the one without: `BDX4` is `BDX3`
/// with the keys respelled and the code appended, and a build decides both deterministically.
/// Queries holding a character the code does not spell have to miss without disturbing the order.
#[test]
fn the_coded_dict_blob_is_byte_identical_to_a_fresh_build_and_answers_every_key() {
    let keys = coded_keys();
    let mut sorted = keys.clone();
    sorted.sort();
    sorted.dedup();
    let fresh = lexindex::DictIndex::build(&keys).unwrap().to_bytes();
    let path = data("golden-5.0.0-dict-coded.bdx");
    let stored = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(&fresh[..4], b"BDX4");
    assert!(
        stored == fresh,
        "golden-5.0.0-dict-coded.bdx changed; regenerate {}",
        path.display()
    );
    for name in ["golden-5.0.0-dict-coded.bdx", "golden-4.3.0-dict.bdx"] {
        let idx = lexindex::DictIndex::load(data(name)).unwrap();
        assert!(idx.sections().chars > 0, "{name}");
        assert_eq!(idx.len(), sorted.len());
        for (rank, key) in sorted.iter().enumerate() {
            assert_eq!(idx.id(key), Some(rank as u64), "{name}: {key:?}");
            assert_eq!(
                idx.key(rank as u64).as_deref(),
                Some(key.as_str()),
                "{name}: {rank}"
            );
        }
        // `ё`, capitals and ideographs past the hundred and ten are spelled by nothing in the code.
        for stranger in ["ёж", "Москва", "龍", "北", "", "-", "а-0"] {
            let rank = sorted.partition_point(|k| k.as_str() < stranger) as u64;
            let member = sorted
                .binary_search_by(|k| k.as_str().cmp(stranger))
                .is_ok();
            assert_eq!(
                idx.id(stranger),
                member.then_some(rank),
                "{name}: {stranger:?}"
            );
            assert_eq!(idx.lower_bound(stranger), rank, "{name}: {stranger:?}");
        }
        let walked: Vec<String> = idx.iter().map(|(k, _)| k).collect();
        assert_eq!(walked, sorted, "{name}");
    }
}

/// The keys `golden-5.0.0-dict-labels.bdx` was built from: paths under a few directories whose
/// names recur under many parents, from a fixed generator — the shape a dictionary of trie labels
/// is for.
fn labelled_keys() -> Vec<String> {
    const DIRS: [&str; 5] = ["usr/share", "usr/lib", "home/me/src", "opt/tool", "var/log"];
    const NAMES: [&str; 7] = [
        "locale/translations",
        "python3.14/site-packages",
        "icons/hicolor/48x48",
        "documentation/reference-manual",
        "node_modules/.bin",
        "release-notes/changelog-archive",
        "include/subdir",
    ];
    const FILES: [&str; 4] = ["index.html", "README.md", "__init__.py", "Makefile"];
    let mut x = 11u32;
    let mut next = |m: usize| {
        x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (x >> 16) as usize % m
    };
    (0..6000)
        .map(|i| {
            format!(
                "/{}/{}/{}-{}/{}",
                DIRS[next(DIRS.len())],
                NAMES[next(NAMES.len())],
                NAMES[next(NAMES.len())],
                i % 211,
                FILES[next(FILES.len())]
            )
        })
        .collect()
}

/// The first blob whose dictionary names trie labels, pinned like the others: `BDX5` is `BDX3`
/// with the labels as a nested blob behind the phrases, and a build decides them deterministically.
#[test]
fn the_labelled_dict_blob_is_byte_identical_to_a_fresh_build_and_answers_every_key() {
    let keys = labelled_keys();
    let mut sorted = keys.clone();
    sorted.sort();
    sorted.dedup();
    let fresh =
        lexindex::DictIndex::build_with(&keys, lexindex::DictLayout::new(256).with_labels(true))
            .unwrap()
            .to_bytes();
    let path = data("golden-5.0.0-dict-labels.bdx");
    let stored = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(&fresh[..4], b"BDX5");
    assert!(
        stored == fresh,
        "golden-5.0.0-dict-labels.bdx changed; regenerate {}",
        path.display()
    );
    #[cfg(feature = "fuzzing")]
    assert!(lexindex::fuzzing::load_dict(&stored) && lexindex::fuzzing::inspect(&stored));
    #[cfg_attr(
        not(feature = "mmap"),
        expect(unused_mut, reason = "the mapping is pushed with `mmap`")
    )]
    let mut loaded = vec![lexindex::DictIndex::load(&path).unwrap()];
    // SAFETY: a fixture nothing writes while the test runs.
    #[cfg(feature = "mmap")]
    loaded.push(unsafe { lexindex::DictIndex::load_mmap(&path) }.unwrap());
    for idx in loaded {
        assert_eq!(idx.len(), sorted.len());
        assert_eq!(idx.sections().total(), stored.len() as u64);
        for (rank, key) in sorted.iter().enumerate() {
            assert_eq!(idx.id(key), Some(rank as u64), "{key:?}");
            assert_eq!(
                idx.key(rank as u64).as_deref(),
                Some(key.as_str()),
                "{rank}"
            );
        }
        for stranger in ["/usr/share/x", "/home/me/src/documentation", "/z", "", "/"] {
            let rank = sorted.partition_point(|k| k.as_str() < stranger) as u64;
            let member = sorted
                .binary_search_by(|k| k.as_str().cmp(stranger))
                .is_ok();
            assert_eq!(idx.id(stranger), member.then_some(rank), "{stranger:?}");
            assert_eq!(idx.lower_bound(stranger), rank, "{stranger:?}");
        }
        let walked: Vec<String> = idx.iter().map(|(k, _)| k).collect();
        assert_eq!(walked, sorted);
    }
}

/// The byte split of the pinned dictionary blob accounts for all of it, and says the same thing
/// about the same bytes as it did when the blob was written. A section that starts drifting is a
/// format change nobody declared.
#[test]
fn the_golden_dict_blobs_sections_account_for_every_byte() {
    let path = data("golden-4.0.0-dict.bdx");
    let idx = lexindex::DictIndex::load(&path).unwrap();
    let s = idx.sections();
    assert_eq!(
        s.total(),
        std::fs::metadata(&path).unwrap().len(),
        "the sections do not add up to the blob"
    );
    assert_eq!(s.header, 72);
    // A head, a restart or an entry: every key is stored exactly once.
    let blocks = (idx.len() as u64).div_ceil(idx.block() as u64);
    assert_eq!(blocks + s.restarts + s.entries, idx.len() as u64);
    // The headers are a stream a shard wide now, so they cost less than the byte an entry `BDX2`
    // spent -- which is the change the blob was re-pinned for.
    assert!(s.entry_headers < s.entries, "{s:?}");
    assert!(s.header_codes > 0, "{s:?}");
    // Where the blob actually goes: the coded suffixes, not the directory around them.
    assert!(s.entry_codes > s.entry_headers + s.entry_wide, "{s:?}");
}

/// 4.5's `BDA1`, the character-wise double array, pinned by its bytes: the characters are
/// labelled by frequency with ties broken by code point and every row takes the lowest base that
/// fits, so a build over the golden keys is this file. It loads -- copied, and mapped, which skips
/// the payload checksum but not the walk over the slots -- every key answers the id `StringIndex`
/// gives it, every stranger `None`, and the occurrence walk over the keys joined into one text is
/// the prefix walk from every character, past the stack buffers and with the empty key left out.
///
/// A change to the layout is a format change: a new magic, and a golden file of its own beside
/// this one, which stays to prove that the blobs 4.5 wrote still load. A change to the labels or
/// the placement alone writes a different `BDA1` that loads the same way: regenerate this file
/// then, as the other golden builds are.
#[test]
fn the_double_array_blob_is_byte_identical_to_a_fresh_build_and_answers_every_key() {
    let keys = keys();
    let fresh = lexindex::DoubleArrayIndex::build(&keys).unwrap().to_bytes();
    let path = data("golden-4.5.0-double-array.bda");
    let stored = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(&fresh[..4], b"BDA1");
    assert!(
        stored == fresh,
        "golden-4.5.0-double-array.bda changed; a new layout takes a new magic, a new placement a \
         regenerated {}",
        path.display()
    );
    let string = lexindex::StringIndex::build(&keys).unwrap();
    let loaded = [
        lexindex::DoubleArrayIndex::load(&path),
        lexindex::DoubleArrayIndex::from_bytes(&stored),
        // SAFETY: a committed blob, and nothing in this process writes to it while mapped.
        #[cfg(feature = "mmap")]
        unsafe {
            lexindex::DoubleArrayIndex::load_mmap(&path)
        },
    ]
    .map(Result::unwrap);
    let text = keys.concat();
    let mut want = Vec::new();
    for (start, _) in text.char_indices() {
        string.for_each_common_prefix(&text[start..], |end, id| {
            if end > 0 {
                want.push((start, start + end, id));
            }
        });
    }
    for idx in &loaded {
        assert_eq!(idx.len(), string.len());
        assert_eq!(idx.to_bytes(), stored);
        for key in &keys {
            assert_eq!(idx.id(key), string.id(key), "{key:?}");
        }
        for stranger in non_members() {
            assert_eq!(idx.id(&stranger), None, "{stranger:?}");
        }
        let mut got = Vec::new();
        idx.for_each_occurrence(&text, |start, end, id| got.push((start, end, id)));
        assert_eq!(got, want);
    }
}

/// `inspect` names every blob in `tests/data/` from its header alone, and refuses the pre-1.0
/// hash blobs the way the loaders do: by the type to rebuild, not as corrupt.
#[test]
fn every_golden_blob_inspects_from_its_header() {
    use lexindex::{BlobKind, inspect, inspect_file};
    for v in VERSIONS {
        let i = inspect_file(data(&format!("golden-{v}-string.bix"))).unwrap();
        assert_eq!(
            (i.kind, i.format.as_str(), i.keys, i.bytes),
            (BlobKind::StringIndex, "BIX4", Some(1000), 1180),
            "{v}"
        );
        let err = inspect_file(data(&format!("golden-{v}-perfect.bmp"))).unwrap_err();
        let err = err.to_string();
        assert!(
            err.contains("< 4.0") && err.contains("PerfectHashIndex::build"),
            "{v}: {err}"
        );
        let err = inspect_file(data(&format!("golden-{v}-compact.bch"))).unwrap_err();
        let err = err.to_string();
        assert!(
            err.contains("< 4.0") && err.contains("CompactHashIndex::build"),
            "{v}: {err}"
        );
    }
    // The fingerprinted arena of 4.0: the same perfect hash, one byte per arena slot more.
    let fingerprinted = inspect_file(data("golden-5.0.0-perfect-fp.bmp")).unwrap();
    let plain = inspect_file(data("golden-5.0.0-perfect.bmp")).unwrap();
    assert_eq!(
        (
            fingerprinted.kind,
            fingerprinted.format.as_str(),
            fingerprinted.keys,
            fingerprinted.mph_bytes,
            fingerprinted.side_entries,
            fingerprinted.arena_bytes,
        ),
        (
            BlobKind::PerfectHashIndex,
            "BMP9",
            Some(1000),
            plain.mph_bytes,
            Some(0),
            plain.arena_bytes.map(|b| b + 1008), // 63 blocks of 16 slots, one byte each
        )
    );
    // The overflow arena of 4.0: one 300-byte key more, its block's offsets behind the data — the
    // same 63 blocks, plus the key, a 68-byte entry and an 8-byte trailer.
    let overflow = inspect_file(data("golden-5.0.0-perfect-overflow.bmp")).unwrap();
    assert_eq!(
        (
            overflow.format.as_str(),
            overflow.keys,
            overflow.side_entries,
            overflow.arena_bytes,
        ),
        (
            "BMP9",
            Some(1001),
            Some(0),
            plain.arena_bytes.map(|b| b + 300 + 68 + 8),
        )
    );
    // The closed index of 4.0: the same perfect hash over the same keys as the other hash blobs,
    // and nothing else -- 36 bytes of header, then the `MPH3` region.
    let closed = inspect_file(data("golden-5.0.0-closed.bcl")).unwrap();
    assert_eq!(
        (
            closed.kind,
            closed.format.as_str(),
            closed.keys,
            closed.mph_bytes,
            closed.side_entries,
            closed.arena_bytes,
            closed.fingerprint_bits,
            closed.bytes,
        ),
        (
            BlobKind::ClosedHashIndex,
            "BCL3",
            Some(1000),
            plain.mph_bytes,
            Some(0),
            None,
            None,
            36 + plain.mph_bytes.unwrap(),
        )
    );
    // The dictionary of 2.0: 48 bytes of header, the symbol table, the keys and the arrays.
    let dict = inspect_file(data("golden-2.0.0-dict.bdx")).unwrap();
    assert_eq!(
        (
            dict.kind,
            dict.format.as_str(),
            dict.keys,
            dict.mph_bytes,
            dict.side_entries,
            dict.fingerprint_bits,
        ),
        (BlobKind::DictIndex, "BDX1", Some(1000), None, None, None)
    );
    assert!(dict.arena_bytes.unwrap() < dict.bytes);
    // The dictionary of 4.3 in a character code, which is its last section.
    let coded = inspect_file(data("golden-4.3.0-dict.bdx")).unwrap();
    assert_eq!(
        (coded.kind, coded.format.as_str(), coded.keys),
        (BlobKind::DictIndex, "BDX4", Some(1996))
    );
    assert_eq!(
        coded.bytes,
        std::fs::metadata(data("golden-4.3.0-dict.bdx"))
            .unwrap()
            .len()
    );
    // The hash blobs of 1.0 to 2.0 are refused the way the loaders refuse them — old, not
    // corrupt — while their standalone perfect-hash tables still inspect: a table is keyed on
    // nothing but the hashes it was handed.
    for (v, mphf, mph) in [
        ("1.0.0", "MPH1", 521),
        ("1.1.0", "MPH2", 429),
        ("2.0.0", "MPH2", 441),
    ] {
        for (kind, ext) in [
            ("PerfectHashIndex", "perfect.bmp"),
            ("CompactHashIndex", "compact.bch"),
        ] {
            let err = inspect_file(data(&format!("golden-{v}-{ext}"))).unwrap_err();
            let err = err.to_string();
            assert!(err.contains("< 4.0") && err.contains(kind), "{v}: {err}");
        }
        let i = inspect_file(data(&format!("golden-{v}-mphf.bin"))).unwrap();
        assert_eq!(
            (i.kind, i.format.as_str(), i.keys, i.mph_bytes, i.bytes),
            (BlobKind::Mphf, mphf, Some(1000), Some(mph), mph),
            "{v}"
        );
    }
    // The 4.0 pair and the table inside them: one perfect hash, no side entries over these keys,
    // and the arena of a `CompactHashIndex` at its default width is one byte per key.
    let mph = plain.mph_bytes.unwrap();
    assert_eq!(
        (
            plain.kind,
            plain.keys,
            plain.side_entries,
            plain.arena_bytes
        ),
        (
            BlobKind::PerfectHashIndex,
            Some(1000),
            Some(0),
            Some(plain.bytes - 36 - mph)
        )
    );
    let i = inspect_file(data("golden-5.0.0-compact.bch")).unwrap();
    assert_eq!(
        (
            i.kind,
            i.format.as_str(),
            i.keys,
            i.fingerprint_bits,
            i.mph_bytes,
            i.arena_bytes,
            i.side_entries
        ),
        (
            BlobKind::CompactHashIndex,
            "BCH9",
            Some(1000),
            Some(8),
            Some(mph),
            Some(1000),
            Some(0)
        )
    );
    let i = inspect_file(data("golden-5.0.0-mphf.bin")).unwrap();
    assert_eq!(
        (i.kind, i.format.as_str(), i.keys, i.mph_bytes, i.bytes),
        (BlobKind::Mphf, "MPH3", Some(1000), Some(mph), mph)
    );
    // The hashed dictionary: the pinned dictionary inside, the perfect hash the other pins hold
    // over the same keys, and eighteen bits a key of rank and fingerprint.
    let i = inspect_file(data("golden-5.0.0-hashed.bhd")).unwrap();
    let dict_bytes = inspect_file(data("golden-5.0.0-dict.bdx")).unwrap().bytes;
    assert_eq!(
        (
            i.kind,
            i.format.as_str(),
            i.keys,
            i.fingerprint_bits,
            i.mph_bytes,
            i.arena_bytes,
            i.side_entries,
            i.bytes,
        ),
        (
            BlobKind::HashedDictIndex,
            "BHD2",
            Some(1000),
            Some(8),
            Some(mph),
            Some(2250),
            Some(0),
            48 + dict_bytes + mph + 2250,
        )
    );
    // The double array of 4.5: the slots are its arena, and the rest is the header, a code table of
    // two bytes for every code point up to `中` (U+4E2D, the keys' highest in the plane) and the two
    // characters past the plane, `🎉` and `😀`, at eight bytes each. The header is what an index
    // holding no character writes: no slots, no code table, nothing past the plane.
    let header = lexindex::DoubleArrayIndex::build([""])
        .unwrap()
        .serialized_len() as u64;
    let i = inspect_file(data("golden-4.5.0-double-array.bda")).unwrap();
    assert_eq!(
        (
            i.kind,
            i.format.as_str(),
            i.keys,
            i.fingerprint_bits,
            i.mph_bytes,
            i.side_entries,
        ),
        (
            BlobKind::DoubleArrayIndex,
            "BDA1",
            Some(1000),
            None,
            None,
            None
        )
    );
    assert_eq!(
        i.bytes,
        header + i.arena_bytes.unwrap() + 2 * 0x4E2E + 2 * 8
    );
    // Both overlay formats: three keys added and three retired over the 1000-key ordered base.
    for (name, format) in [
        ("golden-0.12.0-overlay.ovl", "OVL1"),
        ("golden-1.0.0-overlay.ovl", "OVL2"),
    ] {
        let i = inspect_file(data(name)).unwrap();
        assert_eq!(
            (i.kind, i.format.as_str(), i.keys),
            (BlobKind::Overlay, format, Some(1000)),
            "{name}"
        );
        let o = i.overlay.unwrap();
        assert_eq!((o.base_tag, o.additions, o.retired), (1, 3, 3), "{name}");
        let base = o.base.unwrap();
        assert_eq!(
            (base.kind, base.format.as_str(), base.keys, base.bytes),
            (BlobKind::StringIndex, "BIX4", Some(1000), 1180),
            "{name}"
        );
    }
    // The header is all it reads: the two specimens the owned loader panics on inspect without
    // one, and the bytes say what the file says.
    for name in ["panicking-1.0.0-string.bix", "panicking-1.0.0-overlay.ovl"] {
        let bytes = std::fs::read(data(name)).unwrap();
        assert_eq!(
            inspect(&bytes).map_err(|e| e.to_string()),
            inspect_file(data(name)).map_err(|e| e.to_string()),
            "{name}"
        );
    }
}

/// `panicking-3.0.0-mphf.bin` is libFuzzer's, from the `parse_mphf` target on 2026-09-16: an `MPH2`
/// blob whose remap, once the v2 upgrade path had decoded it, ran backwards. Every value was inside
/// the image, so the range check passed; what the check missed is that a low part under a repeated
/// high part is whatever the blob says, and `Remap::encode` takes a non-decreasing sequence by
/// contract. The assertion here is that the blob is refused with a structural error rather than
/// reaching that contract -- `from_bytes` is a safe fn on this format, panics included.
#[cfg(all(feature = "fuzzing", feature = "mph"))]
#[test]
fn the_mphf_loader_refuses_a_remap_that_runs_backwards() {
    let bytes = std::fs::read(data("panicking-3.0.0-mphf.bin")).expect("the specimen");
    assert_eq!(bytes.len(), 441);
    assert_eq!(
        &bytes[..4],
        b"MPH2",
        "the specimen is a v2 blob, which is the path it broke"
    );
    assert!(
        !lexindex::fuzzing::parse_mphf(&bytes),
        "the blob loaded; it must be refused"
    );
}

/// `panicking-4.0.0-mphf-window.bin` is libFuzzer's, from the `parse_mphf` target on 2026-09-20,
/// 996 106 executions into the campaign on the commit that was to be tagged. An `MPH1` blob whose
/// `slots_per_part` is `u64::MAX - 1`: the guard that keeps a part's slots inside its own stride
/// read `stride < slots_per_part + 63`, and that add wrapped. Debug panicked on it; the release
/// profile has no overflow checks, so there the wrapped window was small enough that any stride
/// cleared it and the geometry went through. Every neighbouring check was already `checked_*` --
/// this one add was the omission.
#[cfg(all(feature = "fuzzing", feature = "mph"))]
#[test]
fn the_mphf_loader_refuses_a_slot_window_that_overflows() {
    let bytes = std::fs::read(data("panicking-4.0.0-mphf-window.bin")).expect("the specimen");
    assert_eq!(bytes.len(), 443);
    assert_eq!(
        &bytes[..4],
        b"MPH1",
        "the specimen is a v1 blob, which is the path it broke"
    );
    assert_eq!(
        u64::from_le_bytes(bytes[40..48].try_into().expect("8 bytes")),
        u64::MAX - 1,
        "slots_per_part is what overflows; if this moves the specimen no longer covers the bug"
    );
    assert!(
        !lexindex::fuzzing::parse_mphf(&bytes),
        "the blob loaded; it must be refused"
    );
}

/// `tiered-4.0.0-dict.bdx` is the one pinned blob whose shard bought phrases, so it is the only
/// fixture that reaches `decode_tiered` and `compare_tiered`. It is **not** regenerable from this
/// test's corpus: the miner only runs past `MINE_MIN` keys, and a blob built from that many is
/// eighteen times this one's size — too large to keep as a fuzz seed, which is the other job this
/// file does. It was written by a build with that threshold lowered, and nothing but the
/// threshold; the loader neither knows nor cares how many keys the builder saw.
#[test]
fn the_pinned_tiered_blob_answers_every_key_through_the_phrase_codec() {
    let path = data("tiered-4.0.0-dict.bdx");
    let idx =
        lexindex::DictIndex::load(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(idx.len(), 1024);
    assert!(
        idx.sections().phrases > 0,
        "the fixture no longer carries a phrase dictionary, so it no longer covers the codec"
    );
    for rank in 0..idx.len() as u64 {
        let key = idx.key(rank).unwrap_or_else(|| panic!("{rank}"));
        assert_eq!(idx.id(&key), Some(rank), "{key:?}");
    }
    let walked: Vec<String> = idx.iter().map(|(k, _)| k).collect();
    let mut sorted = walked.clone();
    sorted.sort();
    assert_eq!(walked, sorted, "the walk is not in key order");
}

/// The pinned labelled and character-coded blobs, read back from the blob alone. The tests that pin
/// them build each one fresh first, which is most of their cost; this one is small enough for Miri,
/// the only check on what the two decoders write into a key's spare capacity before they set its
/// length.
#[test]
fn the_labelled_and_coded_blobs_read_back_without_a_build() {
    for name in [
        "golden-5.0.0-dict-labels.bdx",
        "golden-5.0.0-dict-coded.bdx",
    ] {
        let idx = lexindex::DictIndex::load(data(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        for rank in (0..idx.len() as u64).step_by(if cfg!(miri) { 97 } else { 1 }) {
            let key = idx.key(rank).unwrap_or_else(|| panic!("{name}: {rank}"));
            assert_eq!(idx.id(&key), Some(rank), "{name}: {key:?}");
        }
        assert_eq!(idx.key(idx.len() as u64), None, "{name}");
    }
}

/// `panicking-4.5.0-dict-route.bdx` is libFuzzer's, from the `parse_dict` target's daily run on
/// 2026-09-25 against 4.5.0, and would not minimise below its 10 410 bytes: a `BDX4` blob whose
/// restart keys run out of order. A block's restart words route a lookup to its microblock, and
/// the route counts the bytes the probe shares with the word below it. Ascending words make that
/// word's first difference a byte the probe has; these were not ascending, the word taken as below
/// was above, and the two agreed on the probe's zero padding, so the scan began past the probe's
/// end. The fuzz build and debug panicked on the subtraction; a release build compared the stored
/// suffix against more of the padding, and a packed dictionary's compare slices the probe from
/// there, which panics in any build. Words out of order now leave the block to its restart run.
/// The shim loads the blob every way it loads -- checked, framed and routed -- and queries each.
#[cfg(all(feature = "fuzzing", feature = "mph"))]
#[test]
fn a_dictionary_whose_restarts_run_out_of_order_answers_without_panicking() {
    let bytes = std::fs::read(data("panicking-4.5.0-dict-route.bdx")).expect("the specimen");
    assert_eq!(bytes.len(), 10_410);
    assert_eq!(&bytes[..4], b"BDX4");
    lexindex::fuzzing::load_dict(&bytes);
}

/// `panicking-3.0.0-mphf-slice.bin` is libFuzzer's too, from the run that followed the fix above:
/// an `MPH3` blob whose first level claims a slice of one. A level's stride is its slice shifted
/// down by the geometry's mode bits, so a slice narrower than one shift leaves a stride of zero
/// and a shift of 64 — `stride_for`'s `debug_assert!` caught it in the fuzz build, and a release
/// build would have addressed the level with whatever that arithmetic wraps to. `slice_for` never
/// returns under 256, so the shape cannot come out of a build.
#[cfg(all(feature = "fuzzing", feature = "mph"))]
#[test]
fn the_mphf_loader_refuses_a_level_whose_slice_is_narrower_than_its_stride() {
    let bytes = std::fs::read(data("panicking-3.0.0-mphf-slice.bin")).expect("the specimen");
    assert_eq!(&bytes[..4], b"MPH3", "the specimen is a v3 blob");
    assert_eq!(
        u64::from_le_bytes(bytes[64..72].try_into().unwrap()),
        1000,
        "the first level's key count"
    );
    assert_eq!(
        u64::from_le_bytes(bytes[80..88].try_into().unwrap()),
        1,
        "the slice that does it"
    );
    assert!(
        !lexindex::fuzzing::parse_mphf(&bytes),
        "the blob loaded; it must be refused"
    );
}

/// `hanging-5.0.0-perfect-zero-width.bmp` is libFuzzer's, from the `parse_perfect` target's daily
/// run on 2026-10-12 against the unreleased merged arena: one of four inputs that each held a load
/// for the run's whole half hour. A merged arena whose entries have no bits makes a table of no
/// bytes for any slot count, so the header's count went unchecked and the load validated every
/// slot it claimed. A zero-width entry now describes one key at most. The unverified frame is the
/// path that hung; the checked load stops at the payload checksum first.
#[cfg(all(feature = "fuzzing", feature = "mph"))]
#[test]
fn a_merged_arena_of_zero_width_entries_is_refused_at_once() {
    let bytes = std::fs::read(data("hanging-5.0.0-perfect-zero-width.bmp")).expect("the specimen");
    assert_eq!(bytes.len(), 695);
    assert_eq!(&bytes[..4], b"BMP9");
    assert!(!lexindex::fuzzing::parse_perfect_frame(&bytes, false));
    assert!(!lexindex::fuzzing::parse_perfect_frame(&bytes, true));
}
