//! The measurement harnesses' one counting allocator (ADR-0086, ADR-0243).
//!
//! Tracks live and peak heap allocations signed so that underflow trips
//! an explicit assertion rather than wrapping.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// A pass-through allocator that counts heap allocations and memory usage.
pub struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
/// Bytes currently allocated — the resident-bytes signal for a cache arm.
static LIVE: AtomicI64 = AtomicI64::new(0);
/// High-water mark of [`LIVE`] since the last [`reset_peak`].
static PEAK_LIVE: AtomicI64 = AtomicI64::new(0);

fn live_grew(by: i64) {
    let now = LIVE.fetch_add(by, Ordering::Relaxed) + by;
    PEAK_LIVE.fetch_max(now, Ordering::Relaxed);
}

// SAFETY: every method tallies the counters with relaxed atomic arithmetic
// on statics — no allocator memory is read or written — and forwards the
// caller's pointer and layout to the identical `System` method unchanged.
// `GlobalAlloc`'s contract is therefore `System`'s own, and the counters
// are advisory figures no allocation depends on.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        live_grew(layout.size() as i64);
        // SAFETY: `layout` is the caller's valid layout; `System` is the
        // platform allocator and receives it unmodified.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        // SAFETY: `ptr`/`layout` are the pair the caller received from this
        // allocator, which delegated to `System`; forwarding them to
        // `System.dealloc` is the same deallocation `System` promises.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        live_grew(new_size as i64 - layout.size() as i64);
        // SAFETY: `ptr`/`layout` came from this allocator (and so from
        // `System`), and `new_size` is the caller's requested size; both
        // reach `System.realloc` unmodified.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// Allocations since the last [`reset_counts`].
pub fn allocs() -> u64 {
    ALLOCS.load(Ordering::Relaxed)
}

/// Bytes requested from the heap since the last [`reset_counts`].
pub fn alloc_bytes() -> u64 {
    BYTES.load(Ordering::Relaxed)
}

/// Bytes currently allocated by the process. Fails loudly on negative accounting.
pub fn live_u64() -> u64 {
    u64::try_from(LIVE.load(Ordering::Relaxed)).expect("live bytes are non-negative")
}

/// [`live_u64`] as a signed delta — a harness subtracts a baseline, so a
/// freed-while-measuring run must not wrap.
pub fn live() -> i64 {
    LIVE.load(Ordering::Relaxed)
}

/// The high-water mark of live heap bytes since the last [`reset_peak`].
pub fn peak_live() -> i64 {
    PEAK_LIVE.load(Ordering::Relaxed)
}

/// Restart the high-water mark at the current live size.
pub fn reset_peak() {
    PEAK_LIVE.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
}

/// Restart the allocation count and byte sum.
pub fn reset_counts() {
    ALLOCS.store(0, Ordering::Relaxed);
    BYTES.store(0, Ordering::Relaxed);
}

/// Bytes of drift one half of a flat series may show: allocator and table
/// noise, never a per-cycle leak (one 64-byte allocation per cycle is 6.4 KiB
/// a round at 100 cycles) (ADR-1062).
pub const FLAT_BUDGET: i64 = 8 * 1024;

/// Live bytes after each of `rounds` rounds of `cycles` calls to `cycle`,
/// after `warm` unread calls that fill caches, interned names and tables.
pub fn live_series(warm: usize, rounds: usize, cycles: usize, mut cycle: impl FnMut()) -> Vec<i64> {
    for _ in 0..warm {
        cycle();
    }
    (0..rounds)
        .map(|_| {
            for _ in 0..cycles {
                cycle();
            }
            live()
        })
        .collect()
}

/// Growth of a series: the smaller of its first-to-middle and middle-to-last
/// lifts. A one-time step moves one half; a per-cycle leak moves both.
pub fn growth(series: &[i64]) -> i64 {
    assert!(
        series.len() >= 4,
        "a series needs at least four readings, got {}",
        series.len()
    );
    let mid = series.len() / 2;
    (series[mid] - series[0]).min(series[series.len() - 1] - series[mid])
}

/// The judge's canary: a cycle that leaks 64 bytes must read red against
/// [`FLAT_BUDGET`], or the judge is blind.
pub fn assert_seeded_leak_reads_red(warm: usize, rounds: usize, cycles: usize) {
    let leaky = live_series(warm, rounds, cycles, || std::mem::forget(vec![0u8; 64]));
    let g = growth(&leaky);
    assert!(
        g > FLAT_BUDGET,
        "the seeded 64 B per cycle leak grew only {g} B over {rounds} rounds: the judge is blind"
    );
}
