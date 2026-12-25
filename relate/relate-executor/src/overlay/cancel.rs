//! Cooperative cancellation on the view (ADR-0111): the sampling policy for
//! hot per-row loops and the polls that read the statement's token.

use relate_core::{CancelToken, Result};

use super::{poll_gap, ExecGraph};

/// Sampling mask for cooperative cancellation checks on hot per-row loops
/// (ADR-0111). A tick reads the token when it lands on a window boundary —
/// `ticks & CANCEL_SAMPLE_MASK == 0` for the single-tick form — and a
/// batched add of `n` ticks reads it when the added span crosses one
/// (`(ticks & CANCEL_SAMPLE_MASK) < n`, ADR-0757) — roughly once per 1024
/// iterations either way, so the atomic load is not paid on every row.
const CANCEL_SAMPLE_MASK: usize = 1023;

/// Ticks between two token reads: the sampling interval the mask encodes.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) const CANCEL_SAMPLE_INTERVAL: usize = CANCEL_SAMPLE_MASK + 1;

impl<'a> ExecGraph<'a> {
    /// Check the attached [`CancelToken`], returning
    /// `Error::Cancelled` (`query cancelled`) once it is cancelled. Called at
    /// row-production points and inside long loops; a view without a token is
    /// never cancelled. See ADR-0111. The read itself is
    /// [`CancelToken::check`], the one canonical poll — the same read the
    /// comparison-only evaluation entries take through
    /// [`Self::cancel_token`].
    #[inline]
    pub(crate) fn check_cancelled(&self) -> Result<()> {
        poll_gap::token_read();
        relate_core::check_cancelled(self.cancel)
    }

    /// The statement's bare [`CancelToken`] handle — the cancellation
    /// capability the comparison-only evaluation entries carry (they hold
    /// no view, so they cannot charge, but a regex match must still poll:
    /// ADR-0763 bounds one backtracking attempt, not the row batch
    /// around it). `None` for views that do not participate in
    /// cancellation (tests, diagnostics, the same set as
    /// [`Self::check_cancelled`]'s `None`).
    pub(crate) fn cancel_token(&self) -> Option<&CancelToken> {
        self.cancel
    }

    /// Sample one hot-loop iteration against the statement-wide cancellation
    /// window (ADR-0111).
    ///
    /// This is the single home of the sampling policy: cancellation is
    /// checked at statement entry, at the top of every clause, and — via
    /// this method — inside sampled hot loops, once every
    /// [`CANCEL_SAMPLE_MASK`] + 1 ticks. The counter lives on the statement's
    /// view, not on the call site, so recursive walks (var-length expansion
    /// in `exec/expand.rs`, `eval_walk/pattern.rs`, `exec/gpm.rs`) accumulate
    /// ticks across frames: a fresh per-frame window would let a
    /// bounded-degree `()-[*1..n]->()` walk explore combinatorially many
    /// frames that each stay under the window and never observe
    /// cancellation. The counter wraps so an unbounded loop is safe; every
    /// `CANCEL_SAMPLE_MASK + 1`th tick calls [`Self::check_cancelled`],
    /// which surfaces the typed `Error::Cancelled` (`query cancelled`) once
    /// the token is cancelled.
    #[inline]
    pub(crate) fn cancel_tick(&self) -> Result<()> {
        self.cancel_ticks_n(1)
    }

    /// [`Self::cancel_tick`] for `n` consecutive hot-loop iterations at
    /// once: the batched form the shortest-path reader's per-relationship
    /// ticks take (ADR-0757), so a `HOP_BATCH`-hop batch pays one poll
    /// instead of one per relationship. Semantically identical to `n`
    /// consecutive [`Self::cancel_tick`] calls — the token is read when the
    /// added ticks cross a window boundary, and any span of `n` at least
    /// the window long crosses one.
    #[inline]
    pub(crate) fn cancel_ticks_n(&self, n: usize) -> Result<()> {
        poll_gap::polled();
        relate_core::tokens::poll()?;
        let ticks = self.cancel_ticks.get().wrapping_add(n);
        self.cancel_ticks.set(ticks);
        if (ticks & CANCEL_SAMPLE_MASK) < n {
            self.check_cancelled()?;
        }
        Ok(())
    }
}
