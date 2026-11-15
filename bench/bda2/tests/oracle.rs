//! `Bda2::id` against binary search over the sorted keys, on random key sets over a small mixed
//! alphabet (one-, two-, three- and four-byte characters and NUL), so that rows share slots, keys are
//! prefixes of keys, and a probe's character often lands on another row's leaf: the case the
//! label-free leaf rests on.
use bda2::Bda2;
use proptest::prelude::*;

const ALPHABET: &[char] = &['a', 'b', 'c', '\u{0}', 'é', 'ж', '北', '京', '\u{10348}'];

fn word() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(ALPHABET), 0..12)
        .prop_map(|cs| cs.into_iter().collect())
}

fn agrees<const S: usize>(keys: &[String], probes: &[String], inline_max: usize) {
    let d = Bda2::<S>::build(keys, inline_max).expect("build");
    for (i, k) in keys.iter().enumerate() {
        assert_eq!(d.id(k), Some(i as u32), "member {k:?}");
    }
    for p in probes {
        let want = keys.binary_search(p).ok().map(|r| r as u32);
        assert_eq!(d.id(p), want, "probe {p:?}");
    }
}

fn agrees_fused<const F: u8>(
    keys: &[String],
    probes: &[String],
    inline_max: usize,
    fuse_max: usize,
) {
    let d = Bda2::<8, F>::build_fused(keys, inline_max, fuse_max).expect("build");
    for (i, k) in keys.iter().enumerate() {
        assert_eq!(d.id(k), Some(i as u32), "member {k:?}, fuse_max {fuse_max}");
    }
    for p in probes {
        let want = keys.binary_search(p).ok().map(|r| r as u32);
        assert_eq!(d.id(p), want, "probe {p:?}, fuse_max {fuse_max}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn answers_as_binary_search(
        mut keys in prop::collection::vec(word(), 1..200),
        probes in prop::collection::vec(word(), 0..200),
        inline_max in 0usize..=4,
    ) {
        keys.sort_unstable();
        keys.dedup();
        // Every key with each character in turn swapped: probes that walk a member's path and turn
        // off it one character at a time.
        let mut all = probes;
        for k in keys.iter().take(40) {
            let cs: Vec<char> = k.chars().collect();
            for p in 0..cs.len() {
                for &c in ALPHABET {
                    let mut v = cs.clone();
                    v[p] = c;
                    all.push(v.into_iter().collect());
                }
            }
        }
        agrees::<8>(&keys, &all, inline_max);
        agrees::<7>(&keys, &all, inline_max);
        for fuse_max in [1, 2, 5] {
            agrees_fused::<1>(&keys, &all, inline_max, fuse_max);
        }
        for fuse_max in [1, 2, 4] {
            agrees_fused::<2>(&keys, &all, inline_max, fuse_max);
        }
    }
}
