//! The builders against one oracle: the keys are the input, one a line, and each index built over
//! them must answer what the distinct keys sorted in byte order say -- ranks for the ordered
//! indexes, every prefix the double array's walks report, a dense id each for the hash indexes --
//! before and after its blob is written out and loaded back. The double array is built from every
//! input and one more family from each, picked by the first byte; the keyless hash indexes are
//! also built over the raw lines as bytes. A panic is a builder or a query that disagrees with the
//! oracle; the input is never refused.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    lexindex::fuzzing::build_differential(data);
});
