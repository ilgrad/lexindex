//! The BDA2 prototype under `bench/frontier/frontier_lex`'s protocol, line for line where it can
//! be: read a one-key-per-line file a line at a time, drop empty lines, sort, deduplicate, build
//! once, lay the queries out as `benchmark.cpp`'s shuffled copy of the keys lays them out (the
//! same `shuffled(n, 2)`), time one cold pass with no warm-up, then three more passes, and print
//! `frontier_lex`'s two lines. The `da` kind is `DoubleArrayIndex` through the same code: the
//! control row, which must read what the frontier's `lexindex DoubleArray` row reads.
//!
//!     bda2_frontier <keys.txt> <bda2|bda2s7|bda2b|da>...
//!
//! `bda2` = 8-byte slots, suffixes of up to 4 bytes inline (`da3sim` variant (c)); `bda2s7` the
//! same in 7-byte slots ((g)); `bda2b` = 8-byte slots, no inline suffixes ((b)).
use std::io::BufRead;
use std::time::Instant;

use bda2::Bda2;
use lexindex::DoubleArrayIndex;

/// The longest key libstdc++'s `std::string` keeps inside the object rather than behind a pointer.
const SSO: usize = 15;

fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn shuffled(n: usize, seed: u64) -> Vec<u32> {
    let mut order: Vec<u32> = (0..n as u32).collect();
    let mut s = seed | 1;
    for i in (1..n).rev() {
        let j = (xorshift(&mut s) % (i as u64 + 1)) as usize;
        order.swap(i, j);
    }
    order
}

trait Probe {
    fn build(keys: &[String]) -> Self;
    fn bytes(&self) -> usize;
    fn probe(&self, key: &str) -> u64;
    /// A line about the structure, printed after the passes.
    fn note(&self) -> String {
        String::new()
    }
}

impl Probe for DoubleArrayIndex {
    fn build(keys: &[String]) -> Self {
        DoubleArrayIndex::build(keys).unwrap_or_else(|e| {
            println!("lexindex DoubleArrayIndex refused: {e}");
            std::process::exit(3)
        })
    }
    fn bytes(&self) -> usize {
        self.serialized_len()
    }
    fn probe(&self, key: &str) -> u64 {
        self.id(key).unwrap_or(u64::MAX)
    }
}

struct Proto<const S: usize, const INLINE: usize>(Bda2<S>);

impl<const S: usize, const INLINE: usize> Probe for Proto<S, INLINE> {
    fn build(keys: &[String]) -> Self {
        Proto(Bda2::<S>::build(keys, INLINE).unwrap_or_else(|e| {
            println!("bda2 refused: {e:?}");
            std::process::exit(3)
        }))
    }
    fn bytes(&self) -> usize {
        self.0.bytes()
    }
    #[inline(always)]
    fn probe(&self, key: &str) -> u64 {
        self.0.id(key).map_or(u64::MAX, u64::from)
    }
    fn note(&self) -> String {
        let (buffer, huge) = self.0.buffer();
        let s = &self.0.stats;
        format!(
            "slots {} tail {} B widths {:?} buffer {} B AnonHugePages {} kB",
            s.slots,
            s.tail_bytes,
            self.0.widths(),
            buffer,
            huge.map_or("?".into(), |k| k.to_string())
        )
    }
}

fn run<T: Probe>(keys: &[String], label: &str) {
    let t0 = Instant::now();
    let index = T::build(keys);
    let build_ms = t0.elapsed().as_secs_f64() * 1e3;
    let size_mib = index.bytes() as f64 / (1024.0 * 1024.0);

    // The queries laid out as `frontier_lex` lays them out: keys of up to 15 bytes copied into a
    // 15-byte slot each in probe order, longer ones in heap copies made in key order.
    let order = shuffled(keys.len(), 2);
    let long: Vec<Option<String>> = keys
        .iter()
        .map(|key| (key.len() > SSO).then(|| key.clone()))
        .collect();
    let mut inline = vec![[0u8; SSO]; keys.len()];
    for (slot, &i) in inline.iter_mut().zip(&order) {
        let key = keys[i as usize].as_bytes();
        if key.len() <= SSO {
            slot[..key.len()].copy_from_slice(key);
        }
    }
    let queries: Vec<&str> = order
        .iter()
        .zip(&inline)
        .map(|(&i, slot)| match &long[i as usize] {
            Some(copy) => copy.as_str(),
            None => std::str::from_utf8(&slot[..keys[i as usize].len()]).expect("a key is UTF-8"),
        })
        .collect();

    let mut sink = 0u64;
    let t = Instant::now();
    for q in &queries {
        sink = sink.wrapping_add(index.probe(q));
    }
    let cold = t.elapsed().as_nanos() as f64 / queries.len() as f64;
    let mut passes = Vec::new();
    for _ in 0..3 {
        let t = Instant::now();
        for q in &queries {
            sink = sink.wrapping_add(index.probe(q));
        }
        passes.push(t.elapsed().as_nanos() as f64 / queries.len() as f64);
    }
    let mean = passes.iter().sum::<f64>() / passes.len() as f64;
    let min = passes.iter().cloned().fold(f64::INFINITY, f64::min);
    // Every pass is over keys whose ids are the ranks 0..n: any other sum is a wrong answer.
    let n = keys.len() as u64;
    assert_eq!(
        sink,
        (n * n.saturating_sub(1) / 2).wrapping_mul(4),
        "{label} answered a wrong id"
    );
    println!(
        "{label}: build {build_ms:.0} ms, size {size_mib:.3} MiB ({:.3} B/key), latency cold {cold:.1} ns, then mean {mean:.1} / min {min:.1} ns",
        index.bytes() as f64 / keys.len() as f64,
    );
    println!("{build_ms:.3},{size_mib:.9},{cold:.3}");
    let note = index.note();
    if !note.is_empty() {
        println!("{label}: {note}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: bda2_frontier <keys.txt> <bda2|bda2s7|bda2b|da>...");
        std::process::exit(2);
    }
    // A line at a time, as `std::getline` reads it, as `frontier_lex` does.
    let file = std::fs::File::open(&args[1]).expect("open");
    let mut keys: Vec<String> = std::io::BufReader::new(file)
        .lines()
        .map(|line| line.expect("read"))
        .filter(|line| !line.is_empty())
        .collect();
    keys.sort_unstable();
    keys.dedup();
    eprintln!("{} keys", keys.len());
    for kind in &args[2..] {
        match kind.as_str() {
            "bda2" => run::<Proto<8, 4>>(&keys, "bda2 BDA2 8-byte inline 4"),
            "bda2s7" => run::<Proto<7, 4>>(&keys, "bda2 BDA2 7-byte inline 4"),
            "bda2b" => run::<Proto<8, 0>>(&keys, "bda2 BDA2 8-byte no inline"),
            "da" => run::<DoubleArrayIndex>(&keys, "lexindex DoubleArrayIndex"),
            other => {
                eprintln!("unknown kind {other}");
                std::process::exit(2);
            }
        }
    }
}
