//! The scoped measurement window over the workspace's one counting
//! allocator (`relate_test_support::counting_alloc`, installed as this
//! binary's `#[global_allocator]` in `meter_oracle.rs`).
//!
//! The counters are process-global atomics, never thread-local: the worker
//! threads of a parallel morsel execution (`std::thread::scope`,
//! ADR-0791/0796) allocate on threads the test never names, and a
//! thread-local counter would miss them.
//!
//! Tradeoff: a process-global window also counts every other thread that
//! allocates while it is open. This binary therefore runs all its cases in
//! one `#[test]`, serially, so no sibling test thread can pollute a window.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use relate_test_support::counting_alloc;

static OPEN: AtomicBool = AtomicBool::new(false);
static OPENED: AtomicUsize = AtomicUsize::new(0);
static CLOSED: AtomicUsize = AtomicUsize::new(0);

/// One measurement window: opens on construction, closes on drop.
pub struct Window {
    baseline: i64,
}

impl Window {
    /// Open the window: remember the live level and restart the high-water
    /// mark there. Panics if one is already open: windows never nest.
    pub fn open() -> Self {
        assert!(
            !OPEN.swap(true, Ordering::SeqCst),
            "a measurement window is already open"
        );
        OPENED.fetch_add(1, Ordering::SeqCst);
        let baseline = counting_alloc::live();
        counting_alloc::reset_peak();
        Self { baseline }
    }

    /// The live-byte high-water above the level at `open`, so far.
    pub fn peak_rise(&self) -> u64 {
        u64::try_from(counting_alloc::peak_live() - self.baseline)
            .expect("the high-water mark never falls below the level it restarted at")
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        OPEN.store(false, Ordering::SeqCst);
        CLOSED.fetch_add(1, Ordering::SeqCst);
    }
}

/// Whether every opened window has been closed and none is open.
pub fn windows_balanced() -> bool {
    !OPEN.load(Ordering::SeqCst) && OPENED.load(Ordering::SeqCst) == CLOSED.load(Ordering::SeqCst)
}

/// How many windows have been opened.
pub fn windows_opened() -> usize {
    OPENED.load(Ordering::SeqCst)
}
