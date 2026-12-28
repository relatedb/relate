//! The RANGE index's per-node reverse maps and the mode that decides
//! whether they exist.

use std::collections::HashMap;

use relate_core::{NodeId, ReverseMaps};

use super::OrderKey;
use crate::group_key::GroupKey;

/// Keys one node was posted under. One key stays inline; a second version
/// of the property promotes the arm to a vec.
#[derive(Clone, Debug)]
pub(in crate::graph) enum RevKeys<T> {
    One(T),
    Many(Vec<T>),
}

impl<T: PartialEq + Clone> RevKeys<T> {
    fn insert(&mut self, key: T) {
        match self {
            RevKeys::One(existing) if existing == &key => {}
            RevKeys::One(existing) => {
                let first = existing.clone();
                *self = RevKeys::Many(vec![first, key]);
            }
            RevKeys::Many(keys) => {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
    }

    pub(in crate::graph) fn into_vec(self) -> Vec<T> {
        match self {
            RevKeys::One(key) => vec![key],
            RevKeys::Many(keys) => keys,
        }
    }
}

/// Record that `id` was posted under `key`, so a drain removes it without
/// scanning every key in the index.
pub(in crate::graph) fn remember<T: PartialEq + Clone>(
    map: &mut HashMap<NodeId, RevKeys<T>>,
    id: NodeId,
    key: T,
) {
    match map.entry(id) {
        std::collections::hash_map::Entry::Occupied(mut entry) => entry.get_mut().insert(key),
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(RevKeys::One(key));
        }
    }
}

/// The two reverse maps a [`Reverse::Tracked`] index keeps.
#[derive(Debug, Default)]
pub(in crate::graph) struct TrackedKeys {
    /// Order keys each node was posted under.
    pub(in crate::graph) by_node: HashMap<NodeId, RevKeys<OrderKey>>,
    /// Equality-side keys each node was posted under.
    pub(in crate::graph) eq_by_node: HashMap<NodeId, RevKeys<GroupKey>>,
}

/// The index's reverse-map state: the maps themselves when tracked, nothing
/// when not. The variant owns the data, so an untracked index cannot hold a
/// stale or half-filled map.
#[derive(Debug)]
pub(in crate::graph) enum Reverse {
    Tracked(TrackedKeys),
    Untracked,
}

impl Default for Reverse {
    fn default() -> Self {
        Self::new(ReverseMaps::default())
    }
}

impl Reverse {
    pub(in crate::graph) fn new(mode: ReverseMaps) -> Self {
        match mode {
            ReverseMaps::Tracked => Self::Tracked(TrackedKeys::default()),
            ReverseMaps::Untracked => Self::Untracked,
        }
    }

    #[cfg(any(test, feature = "research"))]
    pub(in crate::graph) fn tracked(&self) -> Option<&TrackedKeys> {
        match self {
            Self::Tracked(keys) => Some(keys),
            Self::Untracked => None,
        }
    }

    pub(in crate::graph) fn tracked_mut(&mut self) -> Option<&mut TrackedKeys> {
        match self {
            Self::Tracked(keys) => Some(keys),
            Self::Untracked => None,
        }
    }
}

/// A drain reached an index that never built its reverse maps. A fixed
/// read-only open posts once at load and never re-posts, so this is a
/// broken invariant of the open mode, never a state to continue from.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::graph) struct UntrackedDrain;

impl std::fmt::Display for UntrackedDrain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "a range index drained a node while its reverse maps are untracked: \
             only a fixed read-only open leaves them untracked, and it never drains",
        )
    }
}
