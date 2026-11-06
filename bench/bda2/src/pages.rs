//! A zeroed byte buffer on transparent huge pages: `src/pages.rs`'s `Pages<u8>::zeroed`, reduced to
//! what the prototype needs, so that its slots sit on 2 MiB pages as `DoubleArrayIndex`'s do and a
//! cold pass pays the same page walks (about none) as the BDA1 row it is compared with.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;

/// A transparent huge page on x86-64.
pub const HUGE: usize = 1 << 21;

pub struct HugeBytes {
    ptr: NonNull<u8>,
    len: usize,
}

impl HugeBytes {
    /// `len` zero bytes, on a huge-page boundary from a huge page up, advised before the first
    /// write so the kernel backs them with huge pages at the fault.
    pub fn zeroed(len: usize) -> Self {
        let Some(layout) = Self::layout(len) else {
            return Self {
                ptr: NonNull::dangling(),
                len,
            };
        };
        // SAFETY: the layout is not zero-sized.
        let raw = unsafe { alloc(layout) };
        let Some(ptr) = NonNull::new(raw) else {
            handle_alloc_error(layout)
        };
        if layout.align() == HUGE {
            advise_huge(raw, layout.size());
        }
        // SAFETY: `len` writable bytes of this allocation; after the advice, the first touch.
        unsafe { std::ptr::write_bytes(raw, 0, len) };
        Self { ptr, len }
    }

    fn layout(len: usize) -> Option<Layout> {
        if len == 0 {
            return None;
        }
        let align = if len >= HUGE { HUGE } else { 64 };
        Some(Layout::from_size_align(len, align).expect("a buffer's bytes fit an address"))
    }

    /// Whole 2 MiB pages of this buffer's mapping the kernel reports as huge, from
    /// `/proc/self/smaps`: the harness prints it beside the cold number.
    pub fn huge_kib(&self) -> Option<u64> {
        let start = self.ptr.as_ptr() as usize;
        let end = start + self.len;
        let smaps = std::fs::read_to_string("/proc/self/smaps").ok()?;
        let mut inside = false;
        let mut total = 0u64;
        for line in smaps.lines() {
            if let Some((range, _)) = line.split_once(' ') {
                if let Some((a, b)) = range.split_once('-') {
                    if let (Ok(a), Ok(b)) =
                        (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16))
                    {
                        inside = a < end && b > start;
                        continue;
                    }
                }
            }
            if inside {
                if let Some(rest) = line.strip_prefix("AnonHugePages:") {
                    total += rest
                        .trim()
                        .trim_end_matches("kB")
                        .trim()
                        .parse::<u64>()
                        .unwrap_or(0);
                }
            }
        }
        Some(total)
    }
}

#[cfg(target_os = "linux")]
fn advise_huge(ptr: *mut u8, bytes: usize) {
    use std::ffi::{c_int, c_void};
    unsafe extern "C" {
        fn madvise(addr: *mut c_void, length: usize, advice: c_int) -> c_int;
    }
    const MADV_DONTNEED: c_int = 4;
    const MADV_HUGEPAGE: c_int = 14;
    let whole = bytes & !(HUGE - 1);
    // SAFETY: a range of this process's own allocation, nothing of which has been read yet; the
    // caller writes every byte after this. The advice writes no byte.
    unsafe {
        if whole > 0 {
            let _ = madvise(ptr.cast(), whole, MADV_DONTNEED);
        }
        let _ = madvise(ptr.cast(), bytes, MADV_HUGEPAGE);
    }
}

#[cfg(not(target_os = "linux"))]
fn advise_huge(_ptr: *mut u8, _bytes: usize) {}

impl Drop for HugeBytes {
    fn drop(&mut self) {
        if let Some(layout) = Self::layout(self.len) {
            // SAFETY: allocated in `zeroed` under this same layout, and freed here once.
            unsafe { dealloc(self.ptr.as_ptr(), layout) };
        }
    }
}

impl Deref for HugeBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: `len` initialised bytes that live as long as `self`.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl DerefMut for HugeBytes {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `deref`, and `&mut self` is the one path to them.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

// SAFETY: the buffer owns its bytes outright, as a `Vec<u8>` does.
unsafe impl Send for HugeBytes {}
// SAFETY: shared access is to `&[u8]`.
unsafe impl Sync for HugeBytes {}
