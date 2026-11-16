//! The double array's text scans hold a window of the text decoded, not the whole text. Its own
//! test binary, because the allocator that counts the bytes is the whole binary's.

use lexindex::{DoubleArrayIndex, MatchBoundary};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is `System`'s, with the caller's arguments; the counters only observe.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `alloc`'s contract, which `System.alloc` asks for.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
            PEAK.fetch_max(live, Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        // SAFETY: `p` came from `alloc` above with this `layout`.
        unsafe { System.dealloc(p, layout) };
        LIVE.fetch_sub(layout.size(), Relaxed);
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// The heap a scan of a 2 MB text holds at its peak, above what was live before it: a window of
/// characters and the longest walk, where decoding the text whole held ten bytes a byte of it.
#[test]
fn a_scan_holds_a_window_of_its_text_not_the_text() {
    let idx = DoubleArrayIndex::build(["ab", "ab中", "b中", "😀", "中😀 a"]).unwrap();
    let text = "ab中😀 ".repeat(200_000);
    for scan in 0..3 {
        let before = LIVE.load(Relaxed);
        PEAK.store(before, Relaxed);
        let mut found = 0usize;
        let mut count = |_: usize, _: usize, _: u64| found += 1;
        match scan {
            0 => idx.for_each_occurrence(&text, &mut count),
            1 => idx.for_each_match(&text, MatchBoundary::Any, &mut count),
            _ => idx.for_each_match(&text, MatchBoundary::Word, &mut count),
        }
        let held = PEAK.load(Relaxed) - before;
        assert!(found >= 200_000, "scan {scan} found {found}");
        assert!(
            held < 64 << 10,
            "scan {scan} held {held} bytes over a text of {} bytes",
            text.len()
        );
    }
}
