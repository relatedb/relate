//! The indexes that served the running PROFILE clause arm (ADR-0957): every
//! serve site that counts a read for `SHOW INDEXES` also names the index
//! here, while the arm is armed, so the clause's operator can say which
//! index its rows came from — and an operator no index served says nothing.
//! The set is arm-local like the COMBINE facts: noted on the thread that
//! served, drained by the clause's tick (and folded in from a parallel
//! worker at its join), never a counter snapshot.

use std::cell::RefCell;

use relate_names::{LabelId, PropKeyId};

use crate::redo::IndexKindSpec;

/// One index that served a lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ServedIndex {
    /// A declared RANGE, TEXT or POINT index over one node `(label,
    /// property)` pair, named by its interned ids.
    Pair {
        kind: IndexKindSpec,
        label: LabelId,
        key: PropKeyId,
    },
    /// A FULLTEXT or VECTOR index, named by the catalog (unique per index).
    Named { name: String },
}

thread_local! {
    static SERVED: RefCell<Vec<ServedIndex>> = const { RefCell::new(Vec::new()) };
}

/// Name `served` as an index the running arm used. One flag read when no
/// PROFILE arm is running — the same gate the phase stamps use — and nothing
/// is built or stored then. A repeated index is kept once.
pub(crate) fn note(served: impl FnOnce() -> ServedIndex) {
    if crate::ctx::is_phase_profiling_armed() {
        absorb(std::iter::once(served()));
    }
}

/// Add already-named indexes (a worker's, at its join) to this thread's set.
pub(crate) fn absorb(indexes: impl IntoIterator<Item = ServedIndex>) {
    // The set is kept only while an arm runs, whoever adds to it.
    if !crate::ctx::is_phase_profiling_armed() {
        return;
    }
    SERVED.with(|set| {
        let mut set = set.borrow_mut();
        for index in indexes {
            if !set.contains(&index) {
                set.push(index);
            }
        }
    });
}

/// Drain this thread's set: the arm's tick takes it as it records the clause,
/// and clears a stray left by an unprofiled statement before the arm starts.
pub(crate) fn take() -> Vec<ServedIndex> {
    SERVED.with(|set| std::mem::take(&mut *set.borrow_mut()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str) -> ServedIndex {
        ServedIndex::Named { name: name.into() }
    }

    #[test]
    fn an_unarmed_thread_notes_nothing() {
        crate::ctx::disarm_phase_profiling();
        let _ = take();
        note(|| named("ft"));
        assert!(take().is_empty());
    }

    #[test]
    fn an_armed_thread_keeps_each_index_once_in_first_served_order() {
        crate::ctx::arm_phase_profiling();
        let _ = take();
        note(|| named("a"));
        note(|| named("b"));
        note(|| named("a"));
        crate::ctx::disarm_phase_profiling();
        assert_eq!(take(), vec![named("a"), named("b")]);
        assert!(take().is_empty(), "a take drains the set");
    }
}
