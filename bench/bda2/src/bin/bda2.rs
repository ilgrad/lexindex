//! Checks and counts for the BDA2 prototype; nothing here prints a time.
//!
//!     bda2 check <keys.txt>                  every key's rank and seven strangers a key, against
//!                                            binary search over the sorted keys, three variants
//!     bda2 count <keys.txt> [stream|real] [L3 MiB]   sizes and the cold pass's simulated loads
//!     bda2 fuse  <keys.txt> <l|b><k> [stream|real] [L3 MiB]   DA-F: check, then count, (c)
//!                                            8B inline4 with chains of up to k labels (`l`) or
//!                                            k ≤ 4 bytes (`b`) folded
//!     bda2 perf  <keys.txt> <bda2|bda2s7|bda2b|da|bda2l<k>|bda2b<k>>   one cold pass between `perf stat --control
//!                                            fd:10,11` enable/disable, queries as frontier_lex
//!
//! Keys are read as `frontier_lex` reads them: lines, empty ones dropped, sorted, deduplicated.
use std::io::{BufRead, Read, Write};

use bda2::Bda2;
use bda2::sim::{Queries, cold_pass, shuffled};

fn read_keys(path: &str) -> Vec<String> {
    let file = std::fs::File::open(path).expect("open");
    let mut keys: Vec<String> = std::io::BufReader::new(file)
        .lines()
        .map(|line| line.expect("read"))
        .filter(|line| !line.is_empty())
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

fn stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.strip_suffix(".txt").unwrap_or(name)
}

/// Strangers spelled from key `i`: one byte more (two ways), the last character dropped, the last
/// character's successor, a character swapped for another key's character at the same position, the
/// first half, and a character no key holds put in the middle. Some are members; the oracle decides.
fn strangers(keys: &[String], i: usize, out: &mut Vec<String>) {
    out.clear();
    let k = &keys[i];
    let chars: Vec<char> = k.chars().collect();
    out.push(format!("{k}\u{7f}"));
    out.push(format!("{k}\u{0}"));
    if chars.len() > 1 {
        out.push(chars[..chars.len() - 1].iter().collect());
    }
    if let Some(&last) = chars.last() {
        if let Some(next) = char::from_u32(last as u32 + 1) {
            let mut s: String = chars[..chars.len() - 1].iter().collect();
            s.push(next);
            out.push(s);
        }
    }
    let p = i % chars.len().max(1);
    let other = &keys[(i.wrapping_mul(7919) + 1) % keys.len()];
    if let Some(c) = other.chars().nth(p) {
        let mut s: Vec<char> = chars.clone();
        if p < s.len() {
            s[p] = c;
            out.push(s.into_iter().collect());
        }
    }
    out.push(chars[..chars.len() / 2].iter().collect());
    let mut s: Vec<char> = chars.clone();
    s.insert(chars.len() / 2, '\u{E000}');
    out.push(s.into_iter().collect());
}

fn check_one<const S: usize>(keys: &[String], inline_max: usize, name: &str) {
    check_built(Bda2::<S>::build(keys, inline_max), keys, name);
}

fn check_built<const S: usize, const F: u8>(
    built: Result<Bda2<S, F>, bda2::BuildError>,
    keys: &[String],
    name: &str,
) {
    let d = match built {
        Ok(d) => d,
        Err(e) => {
            println!("{name}\trefused\t{e:?}");
            return;
        }
    };
    for (i, k) in keys.iter().enumerate() {
        assert_eq!(d.id(k), Some(i as u32), "{name}: member {k:?}");
    }
    let (mut probes, mut absent) = (0usize, 0usize);
    let mut buf = Vec::new();
    for i in 0..keys.len() {
        strangers(keys, i, &mut buf);
        for p in &buf {
            let want = keys.binary_search(p).ok().map(|r| r as u32);
            absent += usize::from(want.is_none());
            probes += 1;
            assert_eq!(d.id(p), want, "{name}: probe {p:?}");
        }
    }
    println!(
        "{name}\tmembers {} all at their rank\tstrangers {probes} probes, {absent} absent, all as binary search answers",
        keys.len()
    );
}

fn check(path: &str) {
    let keys = read_keys(path);
    let s = stem(path);
    check_one::<8>(&keys, 4, &format!("{s}\tbda2 8B inline4"));
    check_one::<7>(&keys, 4, &format!("{s}\tbda2 7B inline4"));
    check_one::<8>(&keys, 0, &format!("{s}\tbda2 8B inline0"));
}

fn count_one<const S: usize>(
    keys: &[String],
    inline_max: usize,
    name: &str,
    queries: Queries,
    l3: usize,
) {
    count_built(Bda2::<S>::build(keys, inline_max), keys, name, queries, l3);
}

fn count_built<const S: usize, const F: u8>(
    built: Result<Bda2<S, F>, bda2::BuildError>,
    keys: &[String],
    name: &str,
    queries: Queries,
    l3: usize,
) {
    let d = match built {
        Ok(d) => d,
        Err(e) => {
            println!("{name}\trefused\t{e:?}");
            return;
        }
    };
    let n = keys.len() as f64;
    let st = &d.stats;
    let order = shuffled(keys.len(), 2);
    let c = cold_pass(&d, keys, &order, queries, l3);
    let w = d.widths();
    let lv = |a: [f64; 4]| format!("{:.3}/{:.3}/{:.3}/{:.3}", a[0], a[1], a[2], a[3]);
    println!(
        "{name}\tkeys={}\tB/key={:.3}\tbytes={}\tslots={}\tnodes={}\tdensity={:.2}%\tlabels={}\ttail_raw={}\ttail={}\tmerge_kept={:.3}\tleaves={}\tinline={}\ttail_leaves={}\tescaped={}\tprefix_keys={}\twidths=L{}/B{}/I{}/O{}\tsteps={:.3}\ttail_reads={:.3}\ttail_bytes={:.2}\ttail_lines={:.3}\tdependent={:.3}\tchain_lines={:.3}\tdep_L1/L2/L3/DRAM={}\ttail_L1/L2/L3/DRAM={}\tchain_L3={:.3}\tchain_DRAM={:.3}\ttable_L2+={:.3}\tquery_DRAM={:.3}\ttlb_walks={:.4}\tcompulsory={:.3}\tfootprint_MiB={:.2}\thot8_MiB={:.2}\tstraddles={:.3}",
        st.keys,
        d.bytes() as f64 / n,
        d.bytes(),
        st.slots,
        st.nodes,
        100.0 * (st.nodes - 1) as f64 / st.slots.max(1) as f64,
        st.max_label,
        st.tail_raw,
        st.tail_bytes,
        st.tail_bytes as f64 / st.tail_raw.max(1) as f64,
        st.leaves,
        st.inline_leaves,
        st.tail_leaves,
        st.escaped,
        st.prefix_keys,
        w.label,
        w.base,
        w.id,
        w.offset,
        c.steps,
        c.tail_reads,
        c.tail_bytes,
        c.tail_lines,
        c.dependent,
        c.chain_lines,
        lv(c.dep_level),
        lv(c.tail_level),
        c.dep_level[2] + c.tail_level[2],
        c.dep_level[3] + c.tail_level[3],
        c.table_l2_plus,
        c.query_dram,
        c.tlb_walks,
        c.compulsory,
        c.footprint_mib,
        c.hot_mib,
        c.straddles,
    );
}

fn count(path: &str, queries: Queries, l3_mib: usize) {
    let keys = read_keys(path);
    let s = stem(path);
    let q = match queries {
        Queries::Stream => "stream",
        Queries::Real => "real",
    };
    let l3 = l3_mib << 20;
    count_one::<8>(&keys, 4, &format!("{s}\t(c) 8B inline4\t{q}"), queries, l3);
    count_one::<7>(&keys, 4, &format!("{s}\t(g) 7B inline4\t{q}"), queries, l3);
    count_one::<8>(&keys, 0, &format!("{s}\t(b) 8B inline0\t{q}"), queries, l3);
}

/// DA-F: the fused build checked as `check` checks, then counted beside (c).
fn fuse(path: &str, form: &str, queries: Queries, l3_mib: usize) {
    let k: usize = form[1..].parse().expect("l<k> or b<k>");
    match &form[..1] {
        "l" => fuse_as::<1>(path, k, queries, l3_mib),
        "b" => fuse_as::<2>(path, k, queries, l3_mib),
        other => panic!("a fused form is l or b, not {other}"),
    }
}

fn fuse_as<const F: u8>(path: &str, k: usize, queries: Queries, l3_mib: usize) {
    let form = if F == 1 { "L" } else { "B" };
    let keys = read_keys(path);
    let s = stem(path);
    let q = match queries {
        Queries::Stream => "stream",
        Queries::Real => "real",
    };
    let l3 = l3_mib << 20;
    check_built(
        Bda2::<8, F>::build_fused(&keys, 4, k),
        &keys,
        &format!("{s}\t(c)+F{form}{k}"),
    );
    count_one::<8>(&keys, 4, &format!("{s}\t(c) 8B inline4\t{q}"), queries, l3);
    count_built(
        Bda2::<8, F>::build_fused(&keys, 4, k),
        &keys,
        &format!("{s}\t(c)+F{form}{k} 8B inline4\t{q}"),
        queries,
        l3,
    );
}

/// `perf stat -D -1 --control fd:10,11`: enable or disable the counters, and wait for the ack.
fn counters(on: bool) {
    let Ok(mut ctl) = std::fs::OpenOptions::new()
        .write(true)
        .open("/proc/self/fd/10")
    else {
        return;
    };
    ctl.write_all(if on { b"enable\n" } else { b"disable\n" })
        .expect("perf control");
    let mut ack = std::fs::File::open("/proc/self/fd/11").expect("perf ack");
    ack.read_exact(&mut [0u8; 5]).expect("perf ack");
}

fn perf(path: &str, kind: &str) {
    let keys = read_keys(path);
    match kind {
        "bda2" => {
            let d = Bda2::<8>::build(&keys, 4).expect("build");
            perf_pass(&keys, kind, |k| d.id(k).map_or(u64::MAX, u64::from));
        }
        "bda2s7" => {
            let d = Bda2::<7>::build(&keys, 4).expect("build");
            perf_pass(&keys, kind, |k| d.id(k).map_or(u64::MAX, u64::from));
        }
        "bda2b" => {
            let d = Bda2::<8>::build(&keys, 0).expect("build");
            perf_pass(&keys, kind, |k| d.id(k).map_or(u64::MAX, u64::from));
        }
        "da" => {
            let d = lexindex::DoubleArrayIndex::build(&keys).expect("build");
            perf_pass(&keys, kind, |k| d.id(k).unwrap_or(u64::MAX));
        }
        other => {
            let (form, k) = other
                .strip_prefix("bda2")
                .filter(|r| r.len() > 1)
                .map(|r| r.split_at(1))
                .unwrap_or_else(|| panic!("unknown kind {other}"));
            let k: usize = k.parse().unwrap_or_else(|_| panic!("unknown kind {other}"));
            match form {
                "l" => {
                    let d = Bda2::<8, 1>::build_fused(&keys, 4, k).expect("build");
                    perf_pass(&keys, kind, |k| d.id(k).map_or(u64::MAX, u64::from));
                }
                "b" => {
                    let d = Bda2::<8, 2>::build_fused(&keys, 4, k).expect("build");
                    perf_pass(&keys, kind, |k| d.id(k).map_or(u64::MAX, u64::from));
                }
                _ => panic!("unknown kind {other}"),
            }
        }
    }
}

/// One cold pass in `frontier_lex`'s query layout, the counters on around it alone.
fn perf_pass(keys: &[String], kind: &str, probe: impl Fn(&str) -> u64) {
    let order = shuffled(keys.len(), 2);
    let long: Vec<Option<String>> = keys
        .iter()
        .map(|key| (key.len() > 15).then(|| key.clone()))
        .collect();
    let mut inline = vec![[0u8; 15]; keys.len()];
    for (slot, &i) in inline.iter_mut().zip(&order) {
        let key = keys[i as usize].as_bytes();
        if key.len() <= 15 {
            slot[..key.len()].copy_from_slice(key);
        }
    }
    let queries: Vec<&str> = order
        .iter()
        .zip(&inline)
        .map(|(&i, slot)| match &long[i as usize] {
            Some(copy) => copy.as_str(),
            None => std::str::from_utf8(&slot[..keys[i as usize].len()]).expect("UTF-8"),
        })
        .collect();
    let mut sink = 0u64;
    counters(true);
    for q in &queries {
        sink = sink.wrapping_add(probe(q));
    }
    counters(false);
    let n = keys.len() as u64;
    assert_eq!(sink, n * (n - 1) / 2, "a wrong id");
    println!("{kind} n={n} mode=cold");
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match (a.get(1).map(String::as_str), a.get(2)) {
        (Some("check"), Some(path)) => check(path),
        (Some("count"), Some(path)) => {
            let q = match a.get(3).map(String::as_str) {
                None | Some("real") => Queries::Real,
                Some("stream") => Queries::Stream,
                Some(other) => panic!("queries are stream or real, not {other}"),
            };
            let l3 = a.get(4).map_or(16, |s| s.parse().expect("L3 MiB"));
            count(path, q, l3);
        }
        (Some("perf"), Some(path)) => perf(path, a.get(3).expect("a kind")),
        (Some("fuse"), Some(path)) => {
            let k = a.get(3).expect("l<k> or b<k>");
            let q = match a.get(4).map(String::as_str) {
                None | Some("real") => Queries::Real,
                Some("stream") => Queries::Stream,
                Some(other) => panic!("queries are stream or real, not {other}"),
            };
            let l3 = a.get(5).map_or(16, |s| s.parse().expect("L3 MiB"));
            fuse(path, k, q, l3);
        }
        _ => {
            eprintln!(
                "usage: bda2 check <keys.txt> | count <keys.txt> [stream|real] [L3 MiB] | perf <keys.txt> <kind>"
            );
            std::process::exit(2);
        }
    }
}
