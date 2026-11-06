//! One function built `reps` times over `mphf_vs`'s keys and nothing else: the process `perf stat`
//! and `perf record` read a build's counts from, with the key generation taken out by a run of
//! zero reps. Times are printed per build to steer, not to quote.
//!
//! `build_only <mph3|phastr> [n] [threads] [reps]` — `phastr` is the 8-bit row at bucket size 4.5.
//! `mph3` prints an FNV-1a 64 of the last blob: the byte-identity check across commits and thread
//! counts.
use std::time::Instant;

use dsi_progress_logger::no_logging;
use lexindex::Mphf;
use sux::func::{PHastR, PHastRBuilder};

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xCBF2_9CE4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3)
    })
}

fn status_kb(field: &str) -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status");
    status
        .lines()
        .find_map(|l| l.strip_prefix(field))
        .and_then(|v| v.trim().trim_end_matches(" kB").parse().ok())
        .expect("a VmRSS/VmHWM line")
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let which = args.get(1).map_or("mph3", String::as_str).to_owned();
    let arg =
        |i: usize, default: usize| args.get(i).and_then(|a| a.parse().ok()).unwrap_or(default);
    let (n, threads, reps) = (arg(2, 1_000_000), arg(3, 8), arg(4, 1));
    let keys: Vec<u64> = (0..n as u64).map(splitmix).collect();
    match which.as_str() {
        "mph3" => {
            let mut last = None;
            for _ in 0..reps {
                // The construction peak as `mphf_vs` takes it: the high-water mark over the build
                // above what the process held before it.
                std::fs::write("/proc/self/clear_refs", "5\n").expect("/proc/self/clear_refs");
                let before = status_kb("VmRSS:");
                let t = Instant::now();
                let m = Mphf::build_with_threads(&keys, threads).expect("build");
                eprintln!(
                    "mph3 n {n} threads {threads}: {:.1} ns/key (unquiet), peak {:.1} MB",
                    t.elapsed().as_secs_f64() * 1e9 / n as f64,
                    (status_kb("VmHWM:") - before) / 1024.0
                );
                last = Some(m);
            }
            if let Some(m) = last {
                let blob = m.to_bytes();
                println!(
                    "mph3 n {n} threads {threads}: {} bytes, fnv {:016x}",
                    blob.len(),
                    fnv(&blob)
                );
            }
        }
        "phastr" => {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .expect("rayon pool");
            for _ in 0..reps {
                let t = Instant::now();
                let f = pool.install(|| {
                    <PHastR<u64>>::try_par_new_with_builder(
                        &keys,
                        PHastRBuilder::default().bucket_size(4.5),
                        no_logging![],
                    )
                    .expect("PHastR build")
                });
                eprintln!(
                    "phastr n {n} threads {threads}: {:.1} ns/key (unquiet)",
                    t.elapsed().as_secs_f64() * 1e9 / n as f64
                );
                std::hint::black_box(f);
            }
        }
        other => panic!("unknown function {other}: mph3 or phastr"),
    }
}
