//! `PerfectHashIndex`'s framing parser must survive any bytes at all.
//!
//! Same contract as `parse_compact`, over a wider surface: this one also validates a string arena —
//! an offset table whose ends must span its data — and both revisions still accepted, `BMP9` and
//! `BMPA`.
//!
//! Then it loads the bytes both ways and queries what loaded: every stored key read back and asked
//! for, beside a fixed set of strangers, through `id`, `id_unchecked` and `ids_of`, every answer
//! inside `[0, n)` — the perfect hash, its remap and the side table, which the framing never reads,
//! and a `BMPA` blob's ranks and rank → slot table, which are bounded where a query reads them.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Both settings on the same bytes, rather than stealing a byte of the input to choose: the seed
    // corpus is real blobs from `tests/data`, and a target that shifted them by one byte would
    // reject every seed on the magic and never get past the first branch. `verify` is the owned
    // load's payload checksum, which the memory-mapped path skips.
    let _ = lexindex::fuzzing::parse_perfect_frame(data, false);
    let _ = lexindex::fuzzing::parse_perfect_frame(data, true);
    let _ = lexindex::fuzzing::load_perfect(data);
});
