//! Cooperative query cancellation (ADR-0111).
//!
//! A [`CancelToken`] is a shared flag. A caller (for example a transport
//! enforcing a query timeout or handling a disconnect) holds one handle and
//! cancels it; the thread executing the query holds a cloned handle and stops
//! at its next cancellation check with a typed error whose message contains
//! `"query cancelled"`.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// A cooperative cancellation flag shared between a query's caller and the
/// worker executing it (ADR-0111).
///
/// Cloning shares the same underlying flag, so a transport can cancel a query
/// it did not start. A `CancelToken` that is never cancelled lets a query run
/// to completion, which is how [`crate::Error`]'s callers that do not care
/// about cancellation use it.
///
/// ```
/// use relate_core::CancelToken;
///
/// let token = CancelToken::new();
/// assert!(!token.is_cancelled());
/// let transport = token.clone();
/// transport.cancel();
/// assert!(token.is_cancelled());
/// ```
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    state: Arc<TokenState>,
}

/// The state every clone of a token shares: one allocation per token.
#[derive(Debug, Default)]
struct TokenState {
    cancelled: AtomicBool,
    /// Set (before `cancelled`) only by the statement deadline
    /// ([`crate::deadline`]): the cause that lets the engine answer
    /// [`crate::Error::TimedOut`] rather than a plain cancellation.
    timed_out: AtomicBool,
    /// The polled statement deadline (ADR-0815): nanoseconds from the
    /// process epoch, `0` for none.
    polled_at_nanos: AtomicU64,
    /// Poll counter that strides the clock read.
    polls: AtomicU32,
    /// The host's cancel flag (ADR-0870), installed once per statement.
    #[cfg(any(target_arch = "wasm32", test))]
    signal: OnceLock<CancelSignal>,
    /// Poll counter that strides the flag read. Its own counter, because the
    /// clock stride only runs while a deadline is set.
    #[cfg(any(target_arch = "wasm32", test))]
    signal_polls: AtomicU32,
}

/// The host's cancel flag for a running statement (ADR-0870): element `0`
/// of an `Int32Array` over a `SharedArrayBuffer` that another thread of the
/// host sets. Level-triggered: any non-zero value cancels, the engine only
/// reads it, and the host clears it once the statement has settled.
#[cfg(target_arch = "wasm32")]
#[derive(Debug, Clone)]
pub struct CancelSignal(js_sys::Int32Array);

#[cfg(target_arch = "wasm32")]
impl CancelSignal {
    /// The flag over `view`, element `0`. `None` when `view` is not an
    /// `Int32Array` over a `SharedArrayBuffer` of at least one element:
    /// a non-shared buffer is never written while the statement runs.
    pub fn new(view: js_sys::Int32Array) -> Option<Self> {
        use wasm_bindgen::JsCast;
        let shared = view.buffer().is_instance_of::<js_sys::SharedArrayBuffer>();
        (shared && view.length() >= 1).then_some(Self(view))
    }

    /// Whether the host has raised the flag. A read the engine cannot make
    /// fails closed as a cancellation, never as "not raised".
    fn raised(&self) -> bool {
        js_sys::Atomics::load(&self.0, 0) != Ok(0)
    }
}

/// A test stand-in for the host's flag: an atomic the test raises.
#[cfg(all(test, not(target_arch = "wasm32")))]
#[derive(Debug, Clone)]
pub struct CancelSignal(pub Arc<std::sync::atomic::AtomicI32>);

#[cfg(all(test, not(target_arch = "wasm32")))]
impl CancelSignal {
    fn raised(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }
}

/// Clock reads happen once per this many polls of a bounded statement.
const CLOCK_STRIDE: u32 = 256;

/// The host's cancel flag is read once per this many polls (ADR-0870): the
/// clock's cadence, so one stride policy serves both polled sources.
#[cfg(any(target_arch = "wasm32", test))]
const SIGNAL_STRIDE: u32 = CLOCK_STRIDE;

/// Whether this is a poll that reads a source: one in every `stride` on
/// `counter`. The one home of the strided-poll policy for the clock and the
/// host flag.
fn stride_due(counter: &AtomicU32, stride: u32) -> bool {
    counter
        .fetch_add(1, Ordering::Relaxed)
        .is_multiple_of(stride)
}

/// Nanoseconds since the process epoch, `+1` so a reading is never the
/// `0` that means "no deadline".
fn clock_nanos() -> u64 {
    static EPOCH: OnceLock<web_time::Instant> = OnceLock::new();
    let epoch = *EPOCH.get_or_init(web_time::Instant::now);
    u64::try_from(epoch.elapsed().as_nanos() + 1).unwrap_or(u64::MAX)
}

impl CancelToken {
    /// A fresh token that is not cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancel the query sharing this token. Idempotent.
    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::Release);
    }

    /// Whether [`Self::cancel`] has been called on this token or any clone.
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    /// Cancel because the statement deadline passed. The cause is stored
    /// first, so an observer that sees the cancellation also sees why.
    pub(crate) fn cancel_timed_out(&self) {
        self.state.timed_out.store(true, Ordering::Release);
        self.cancel();
    }

    /// Set the polled deadline `budget_nanos` from now (ADR-0815);
    /// [`Self::check`] cancels with the timeout cause once it passes. The
    /// polled form of the statement deadline, for a target with no timer
    /// thread.
    #[cfg(any(target_arch = "wasm32", test))]
    pub(crate) fn set_polled_deadline(&self, budget_nanos: u64) {
        self.state.polled_at_nanos.store(
            clock_nanos().saturating_add(budget_nanos),
            Ordering::Release,
        );
    }

    /// Clear the polled deadline.
    #[cfg(any(target_arch = "wasm32", test))]
    pub(crate) fn clear_polled_deadline(&self) {
        self.state.polled_at_nanos.store(0, Ordering::Release);
    }

    /// Install the host's cancel flag on this token (ADR-0870); `false`
    /// when the token already carries one, which stays. A token carries one
    /// flag for its life: a connection hands its own flag to every
    /// statement's token, so a reused token already holds the same flag.
    #[cfg(any(target_arch = "wasm32", test))]
    pub fn install_signal(&self, signal: CancelSignal) -> bool {
        self.state.signal.set(signal).is_ok()
    }

    /// Read the host's flag on every [`SIGNAL_STRIDE`]th poll; a non-zero
    /// value cancels. Nothing is read once the token is cancelled, so the
    /// first cause stands.
    #[cfg(any(target_arch = "wasm32", test))]
    fn poll_signal(&self) {
        let Some(signal) = self.state.signal.get() else {
            return;
        };
        if self.is_cancelled() {
            return;
        }
        if stride_due(&self.state.signal_polls, SIGNAL_STRIDE) && signal.raised() {
            self.cancel();
        }
    }

    /// No host flag on a native build.
    #[cfg(not(any(target_arch = "wasm32", test)))]
    fn poll_signal(&self) {}

    /// Read the clock on every [`CLOCK_STRIDE`]th poll of a bounded
    /// statement; one relaxed load for an unbounded one. A token already
    /// cancelled keeps its cause: a deadline passing during the unwind of an
    /// external cancel does not turn it into a timeout.
    fn poll_deadline(&self) {
        let at = self.state.polled_at_nanos.load(Ordering::Acquire);
        if at == 0 || self.is_cancelled() {
            return;
        }
        if stride_due(&self.state.polls, CLOCK_STRIDE) && clock_nanos() >= at {
            self.cancel_timed_out();
        }
    }

    /// Whether the cancellation (if any) came from the statement deadline.
    pub fn timed_out(&self) -> bool {
        self.state.timed_out.load(Ordering::Acquire)
    }

    /// The one canonical cancellation poll (ADR-0111): `Ok(())` while the
    /// statement runs, the typed cancellation error once a caller (or the
    /// statement deadline) cancelled. Every evaluation site that can run
    /// slow work reads this — the view's `check_cancelled`, the
    /// comparison-only regex entries that hold no view but carry the
    /// bare handle — so the read has one spelling and one home.
    pub fn check(&self) -> crate::Result<()> {
        self.poll_signal();
        self.poll_deadline();
        if self.is_cancelled() {
            Err(crate::Error::cancelled())
        } else {
            Ok(())
        }
    }
}

/// The one cancellation poll for an optional handle: `Ok(())` while the
/// statement runs, the typed cancellation error once a caller (or the
/// statement deadline) cancelled. `None` is a statement that does not
/// participate in cancellation (tests, diagnostics, the internal write
/// views) and is never cancelled. Every site that holds the optional form
/// reads this — the executor view's `check_cancelled` and the vector
/// companion's build loop — so the policy has one spelling beside
/// [`CancelToken::check`].
pub fn check_cancelled(token: Option<&CancelToken>) -> crate::Result<()> {
    match token {
        Some(token) => token.check(),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn clones_share_the_flag() {
        let token = CancelToken::new();
        let clone = token.clone();
        assert!(!clone.is_cancelled());
        token.cancel();
        assert!(clone.is_cancelled());
        clone.cancel();
        assert!(token.is_cancelled());
    }

    /// A polled deadline cancels with the timeout cause once it passes,
    /// and clearing it first leaves the statement running.
    #[test]
    fn a_polled_deadline_times_the_token_out() {
        let token = CancelToken::new();
        token.set_polled_deadline(20_000_000);
        assert!(token.check().is_ok());
        std::thread::sleep(Duration::from_millis(40));
        let mut polls = 0;
        while token.check().is_ok() {
            polls += 1;
            assert!(polls <= 2 * CLOCK_STRIDE, "deadline never observed");
        }
        assert!(token.timed_out());
        assert!(token.is_cancelled());

        let cleared = CancelToken::new();
        cleared.set_polled_deadline(0);
        cleared.clear_polled_deadline();
        for _ in 0..2 * CLOCK_STRIDE {
            assert!(cleared.check().is_ok());
        }
        assert!(!cleared.timed_out());
    }

    fn signalled() -> (CancelToken, Arc<std::sync::atomic::AtomicI32>) {
        let flag = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let token = CancelToken::new();
        assert!(token.install_signal(CancelSignal(Arc::clone(&flag))));
        (token, flag)
    }

    /// A raised host flag cancels at the next strided read with no timeout
    /// set (the clock stride never runs then), and an unraised one never does.
    #[test]
    fn a_raised_signal_cancels_without_any_deadline() {
        let (quiet, _flag) = signalled();
        for _ in 0..4 * SIGNAL_STRIDE {
            assert!(quiet.check().is_ok());
        }
        assert!(!quiet.is_cancelled());

        let (token, flag) = signalled();
        assert!(token.check().is_ok());
        flag.store(1, Ordering::Release);
        let mut polls = 0;
        while token.check().is_ok() {
            polls += 1;
            assert!(polls <= 2 * SIGNAL_STRIDE, "flag never observed");
        }
        assert!(token.is_cancelled());
        assert!(!token.timed_out());
    }

    /// Level-triggered: any non-zero value cancels, a flag raised before
    /// the statement starts ends it at its first poll, and the engine never
    /// writes the flag.
    #[test]
    fn the_signal_is_level_triggered_and_read_only() {
        let (token, flag) = signalled();
        flag.store(7, Ordering::Release);
        assert!(token.check().is_err());
        assert_eq!(flag.load(Ordering::Acquire), 7);
    }

    /// The first cause stands: an external cancel with a deadline armed
    /// stays a plain cancellation when the deadline passes afterwards.
    #[test]
    fn an_external_cancel_keeps_its_cause_when_a_deadline_follows() {
        let (token, flag) = signalled();
        token.set_polled_deadline(20_000_000);
        flag.store(1, Ordering::Release);
        assert!(token.check().is_err());
        std::thread::sleep(Duration::from_millis(40));
        for _ in 0..2 * CLOCK_STRIDE {
            assert!(token.check().is_err());
        }
        assert!(!token.timed_out());
    }

    /// The optional-handle poll: no token never cancels, and a cancelled
    /// token yields the typed error.
    #[test]
    fn the_optional_poll_reads_its_token() {
        assert!(check_cancelled(None).is_ok());
        let token = CancelToken::new();
        assert!(check_cancelled(Some(&token)).is_ok());
        token.cancel();
        assert_eq!(
            check_cancelled(Some(&token)).unwrap_err(),
            crate::Error::cancelled()
        );
    }
}
