//! The one execution context a store read reuses (ADR-1065): every chunk,
//! group and column decode runs Vortex kernels through an [`ExecutionCtx`],
//! and a fresh context per decode made a whole-node read pay one per touched
//! (chunk, key) and an N-id batch one per touched group. A read now holds one
//! context per part it touches ([`ReadCtx`]) and threads it through every
//! decode of the same call, so a statement's context creations are bounded by
//! the parts it reads, never by its rows, groups or keys, and a context never
//! outlives the call that made it.

use vortex::array::{ExecutionCtx, VortexSessionExecute};
use vortex::session::VortexSession;

// The store-read execution contexts this thread created since the last take —
// the counter test's seam proving a read creates one per part, not one per
// touched (chunk, key) or group. Thread-local: a store read runs on its
// caller's thread, so a sibling test's reads never land in the window.
#[cfg(test)]
thread_local! {
    static EXEC_CTXS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Note one store-read execution context.
#[cfg(test)]
fn note_exec_ctx() {
    EXEC_CTXS.with(|made| made.set(made.get() + 1));
}

/// Take this thread's store-read execution-context count, resetting it — the
/// counter test's reader.
#[cfg(test)]
pub(super) fn take_exec_ctxs() -> u64 {
    EXEC_CTXS.with(|made| made.replace(0))
}

/// One store read's execution context: created from the first session that
/// runs a kernel and reused by every later chunk, group and column of the
/// same part. A read that decodes nothing (a warm point cursor, a zone-settled
/// predicate) creates none.
pub(super) struct ReadCtx {
    /// The session the held context was created from (its address), so a read
    /// over two parts re-creates the context instead of executing a second
    /// part's arrays against the first part's kernel session.
    session: Option<usize>,
    ctx: Option<ExecutionCtx>,
}

impl ReadCtx {
    /// A read's empty context holder.
    pub(super) fn new() -> ReadCtx {
        ReadCtx {
            session: None,
            ctx: None,
        }
    }

    /// The read's execution context on `session`, created on first use and
    /// reused by every later decode of the same part.
    pub(super) fn of(&mut self, session: &VortexSession) -> &mut ExecutionCtx {
        let key = session as *const VortexSession as usize;
        if self.session != Some(key) {
            self.session = Some(key);
            self.ctx = Some(session.create_execution_ctx());
            #[cfg(test)]
            note_exec_ctx();
        }
        self.ctx
            .as_mut()
            .expect("a context exists once its session is recorded")
    }
}
