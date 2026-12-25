//! Work done between cancellation polls (REL8 verification gate P5).
//!
//! The batched hop reader of a shortest-path search reads up to
//! [`HOP_BATCH`](crate::graph::HOP_BATCH) relationships per batch and
//! ticks the statement's cancellation window once per batch
//! ([`ExecGraph::cancel_ticks_n`](super::ExecGraph::cancel_ticks_n), ADR-0757).
//! A batch whose tick goes missing reads an unbounded hub without ever
//! observing a cancellation; no test that never cancels can tell.
//!
//! Behind the off-by-default `test-hooks` feature this module counts the
//! relationships read since the last poll, and since the last token read, and
//! publishes the largest gap of each. A default build compiles every hook to
//! an empty inline function: no counter, no symbol.
//!
//! A second seam makes the cancel point deterministic: a test arms "cancel the
//! statement's token once N relationships have been read" and reads back how
//! many relationships the search read after that point. No thread, no clock.
//!
//! The running counts are thread-local; the armed cancel is process-wide. A view is `!Sync` and a search reads
//! its hops and ticks on one thread, so a thread's reads and its polls are the
//! same search's; a statement that hops on several threads is measured per
//! thread, each against its own polls. The published maxima are process-wide.

#[cfg(feature = "test-hooks")]
mod on {
    use relate_core::atomic64::AtomicU64;
    use relate_core::CancelToken;
    use std::cell::Cell;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;

    thread_local! {
        static SINCE_POLL: Cell<u64> = const { Cell::new(0) };
        static SINCE_TOKEN: Cell<u64> = const { Cell::new(0) };
    }

    /// The cancel seam's states. Process-wide: a connection runs its
    /// statements on a worker thread of its own, so the thread that arms the
    /// seam is never the one that reads. The one test that arms it owns its
    /// process (a test binary of its own).
    pub(crate) enum CancelSeam {
        Idle,
        /// Relationships still to read before the cancel fires.
        Armed(u64),
        /// The cancel fired; relationships read since, the firing batch included.
        Fired(u64),
    }
    static CANCEL_SEAM: Mutex<CancelSeam> = Mutex::new(CancelSeam::Idle);

    fn seam() -> std::sync::MutexGuard<'static, CancelSeam> {
        CANCEL_SEAM
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    static MAX_POLL_GAP: AtomicU64 = AtomicU64::new(0);
    static MAX_TOKEN_GAP: AtomicU64 = AtomicU64::new(0);
    static TOTAL_WORK: AtomicU64 = AtomicU64::new(0);

    #[inline]
    pub(crate) fn work(n: usize, token: Option<&CancelToken>) {
        let n = n as u64;
        {
            let mut seam = seam();
            *seam = match std::mem::replace(&mut *seam, CancelSeam::Idle) {
                CancelSeam::Idle => CancelSeam::Idle,
                CancelSeam::Fired(read) => CancelSeam::Fired(read + n),
                CancelSeam::Armed(left) if left > n => CancelSeam::Armed(left - n),
                // A view with no token cannot be cancelled: the seam stays
                // armed, so the reader finds it never fired and says so.
                CancelSeam::Armed(left) => match token {
                    Some(token) => {
                        token.cancel();
                        CancelSeam::Fired(n)
                    }
                    None => CancelSeam::Armed(left),
                },
            };
        }
        TOTAL_WORK.fetch_add(n, Ordering::Relaxed);
        SINCE_POLL.with(|c| {
            c.set(c.get() + n);
            MAX_POLL_GAP.fetch_max(c.get(), Ordering::Relaxed);
        });
        SINCE_TOKEN.with(|c| {
            c.set(c.get() + n);
            MAX_TOKEN_GAP.fetch_max(c.get(), Ordering::Relaxed);
        });
    }

    #[inline]
    pub(crate) fn polled() {
        SINCE_POLL.with(|c| c.set(0));
    }

    #[inline]
    pub(crate) fn token_read() {
        SINCE_TOKEN.with(|c| c.set(0));
    }

    pub(crate) fn arm_cancel(after: u64) {
        *seam() = CancelSeam::Armed(after);
    }

    pub(crate) fn take_after_cancel() -> Option<u64> {
        match std::mem::replace(&mut *seam(), CancelSeam::Idle) {
            CancelSeam::Fired(read) => Some(read),
            CancelSeam::Idle | CancelSeam::Armed(_) => None,
        }
    }

    /// The largest gaps seen so far, and the relationships read in all.
    pub(crate) fn snapshot() -> super::PollGaps {
        super::PollGaps {
            max_between_polls: MAX_POLL_GAP.load(Ordering::Relaxed),
            max_between_token_reads: MAX_TOKEN_GAP.load(Ordering::Relaxed),
            relationships_read: TOTAL_WORK.load(Ordering::Relaxed),
        }
    }
}

#[cfg(not(feature = "test-hooks"))]
mod on {
    #[inline(always)]
    pub(crate) fn work(_n: usize, _token: Option<&relate_core::CancelToken>) {}
    #[inline(always)]
    pub(crate) fn polled() {}
    #[inline(always)]
    pub(crate) fn token_read() {}
}

pub(crate) use on::{polled, token_read, work};

/// What the counter saw: relationships read between two polls of the global
/// budget ledger, between two reads of the statement's token, and in all.
#[cfg(feature = "test-hooks")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollGaps {
    pub max_between_polls: u64,
    pub max_between_token_reads: u64,
    pub relationships_read: u64,
}

/// The gaps seen so far in this process, with the bounds the engine promises:
/// one batch between polls, one sampling window plus one batch between token
/// reads. The bounds come from the engine's own constants, never a copy.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn poll_gaps() -> (PollGaps, u64, u64) {
    let batch = crate::graph::HOP_BATCH as u64;
    let window = super::CANCEL_SAMPLE_INTERVAL as u64;
    (on::snapshot(), batch, window + batch)
}

/// Arm the process to cancel the statement's token once `after` relationships
/// have been read by the batched hop reader.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn cancel_after_relationships(after: u64) {
    on::arm_cancel(after);
}

/// Disarm, and answer how many relationships the process's searches read from
/// the batch that crossed the armed cancel point on (that whole batch
/// included); `None` when the cancel never fired.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_relationships_read_after_cancel() -> Option<u64> {
    on::take_after_cancel()
}
