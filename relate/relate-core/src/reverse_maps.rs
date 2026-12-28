//! Whether an open's RANGE indexes keep their per-node reverse maps.
//!
//! The reverse maps exist only so a re-post can drain a node's earlier
//! postings; a fixed read-only open never writes, so it never drains.
//! The facade resolves the mode once per open and holds it on the open's
//! load scope ([`crate::with_reverse_maps`]), the one window in which the
//! indexes are built from a graph the facade does not yet hold: the
//! storage layer constructs and indexes the graph before it returns it.

/// Whether a RANGE index keeps the per-node reverse maps that let a drain
/// remove one node's postings without scanning every key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReverseMaps {
    /// The maps are built and kept current: every writable or following
    /// open, and the default.
    #[default]
    Tracked,
    /// The maps are never built: only a fixed read-only open, which never
    /// drains a node, resolves to this.
    Untracked,
}

#[cfg(test)]
mod tests {
    use crate::{
        current_reverse_maps, resolve_load_threads, run_load_tasks, with_load_scope,
        with_reverse_maps, ReverseMaps,
    };

    #[test]
    fn the_mode_holds_inside_the_window_and_restores_after() {
        assert_eq!(current_reverse_maps(), ReverseMaps::Tracked);
        with_reverse_maps(ReverseMaps::Untracked, || {
            assert_eq!(current_reverse_maps(), ReverseMaps::Untracked);
            with_reverse_maps(ReverseMaps::Tracked, || {
                assert_eq!(current_reverse_maps(), ReverseMaps::Tracked);
            });
            assert_eq!(current_reverse_maps(), ReverseMaps::Untracked);
        });
        assert_eq!(current_reverse_maps(), ReverseMaps::Tracked);
    }

    #[test]
    fn a_panic_inside_the_window_restores_the_mode() {
        let result = std::panic::catch_unwind(|| {
            with_reverse_maps(ReverseMaps::Untracked, || panic!("load failed"));
        });
        assert!(result.is_err());
        assert_eq!(current_reverse_maps(), ReverseMaps::Tracked);
    }

    #[test]
    fn load_workers_inherit_the_mode_of_the_scope_they_run_for() {
        let threads = resolve_load_threads(Some(2)).unwrap();
        let seen = with_load_scope(threads, Default::default(), || {
            with_reverse_maps(ReverseMaps::Untracked, || {
                run_load_tasks(vec![current_reverse_maps, current_reverse_maps])
            })
        });
        assert_eq!(seen, vec![ReverseMaps::Untracked; 2]);
    }
}
