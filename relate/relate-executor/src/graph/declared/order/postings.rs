//! Posting buckets for `RANGE` indexes (`Postings` and `PostingSet`).

use std::collections::{BinaryHeap, HashSet};
use std::ops::ControlFlow;

use relate_core::NodeId;

/// Node ids posted under one key. A unique value stays a single id; a
/// second distinct id promotes the arm to a set.
#[derive(Clone, Debug)]
pub(in crate::graph::declared) enum Postings {
    One(NodeId),
    /// Boxed: the set header is 48 bytes and most buckets are `One`, so the
    /// inline arm would size every bucket to the set.
    Many(Box<PostingSet>),
}

/// The id set behind a [`Postings::Many`]; a named type so the box reads as a
/// deliberate indirection, not a boxed collection.
#[derive(Clone, Debug)]
pub(in crate::graph::declared) struct PostingSet(HashSet<NodeId>);

impl std::ops::Deref for PostingSet {
    type Target = HashSet<NodeId>;
    fn deref(&self) -> &HashSet<NodeId> {
        &self.0
    }
}

impl std::ops::DerefMut for PostingSet {
    fn deref_mut(&mut self) -> &mut HashSet<NodeId> {
        &mut self.0
    }
}

impl Postings {
    pub(super) fn insert(&mut self, id: NodeId) {
        match self {
            Postings::One(existing) if *existing == id => {}
            Postings::One(existing) => {
                let mut set = HashSet::with_capacity(2);
                set.insert(*existing);
                set.insert(id);
                *self = Postings::Many(Box::new(PostingSet(set)));
            }
            Postings::Many(set) => {
                set.insert(id);
            }
        }
    }

    /// `true` when the posting is now empty and the caller should drop the key.
    pub(super) fn remove(&mut self, id: NodeId) -> bool {
        let demote = match self {
            Postings::One(existing) if *existing == id => return true,
            Postings::One(_) => return false,
            Postings::Many(set) => {
                set.remove(&id);
                match set.len() {
                    0 => return true,
                    1 => set.iter().copied().next(),
                    _ => None,
                }
            }
        };
        if let Some(only) = demote {
            *self = Postings::One(only);
        }
        false
    }

    pub(in crate::graph::declared) fn contains(&self, id: NodeId) -> bool {
        match self {
            Postings::One(existing) => *existing == id,
            Postings::Many(set) => set.contains(&id),
        }
    }

    pub(in crate::graph::declared) fn len(&self) -> usize {
        match self {
            Postings::One(_) => 1,
            Postings::Many(set) => set.len(),
        }
    }

    /// The bucket's ids copied out in ascending id order — the one way a
    /// walker takes the postings without the pair's guard: the copy is
    /// made under the guard and the walk runs outside it, so no
    /// `Postings` clone and no guard across node reads. The order is the
    /// walk's contract (ascending ids within a key), not an artifact of
    /// the set's hash layout.
    pub(in crate::graph::declared) fn copy_ids(&self) -> Vec<NodeId> {
        match self {
            Postings::One(id) => vec![*id],
            Postings::Many(set) => {
                let mut ids: Vec<NodeId> = set.iter().copied().collect();
                ids.sort_unstable();
                ids
            }
        }
    }

    /// The lowest id of the bucket, `None` for an empty one — the member an
    /// id-ordered scan meets first, found without copying the rest. The facet
    /// read offers it so that a key shared by an `Int` and an integral `Float`
    /// (one order key) shows the value the scan shows.
    pub(in crate::graph::declared) fn lowest(&self) -> Option<NodeId> {
        match self {
            Postings::One(id) => Some(*id),
            Postings::Many(set) => set.iter().min().copied(),
        }
    }

    /// Up to `cap` lowest ids strictly above `after`, sorted ascending, plus
    /// whether more eligible ids remain in this bucket. Keeps allocation O(cap)
    /// even for heavily tied buckets.
    pub(in crate::graph::declared) fn copy_lowest_after(
        &self,
        after: Option<NodeId>,
        cap: usize,
    ) -> (Vec<NodeId>, bool) {
        if cap == 0 {
            return (Vec::new(), false);
        }
        match self {
            Postings::One(id) => {
                if after.is_none_or(|a| *id > a) {
                    (vec![*id], false)
                } else {
                    (Vec::new(), false)
                }
            }
            Postings::Many(set) => {
                let mut heap = BinaryHeap::with_capacity(cap);
                let mut has_more = false;
                for id in set.iter().copied() {
                    if after.is_some_and(|a| id <= a) {
                        continue;
                    }
                    if heap.len() < cap {
                        heap.push(id);
                    } else if heap.peek().is_some_and(|&max| id < max) {
                        heap.pop();
                        heap.push(id);
                        has_more = true;
                    } else {
                        has_more = true;
                    }
                }
                (heap.into_sorted_vec(), has_more)
            }
        }
    }

    /// The one posting walk: each id in turn until `visit` breaks. A
    /// consumer that needs only some of the postings stops pulling and the
    /// rest are never read. A walker that must carry an answer out without
    /// holding the pair's guard copies the ids ([`Self::copy_ids`]) and
    /// walks the copy itself.
    pub(in crate::graph::declared) fn each<B>(
        &self,
        mut visit: impl FnMut(NodeId) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        match self {
            Postings::One(id) => visit(*id),
            Postings::Many(set) => {
                for id in set.iter() {
                    visit(*id)?;
                }
                ControlFlow::Continue(())
            }
        }
    }

    /// Heap this posting owns beyond its inline `size_of::<Postings>()`: for a
    /// `Many`, the boxed set header plus the table at its capacity
    /// (`hashset_i64_bytes` also counts the 16-byte hasher already inside the
    /// header, so this errs high by that, never low).
    #[cfg(feature = "research")]
    pub(in crate::graph::declared) fn heap_bytes(&self) -> u64 {
        match self {
            Postings::One(_) => 0,
            Postings::Many(set) => {
                std::mem::size_of::<PostingSet>() as u64
                    + crate::memory::hashset_i64_bytes(set.capacity())
            }
        }
    }

    pub(super) fn extend_into(&self, out: &mut HashSet<NodeId>) {
        match self {
            Postings::One(id) => {
                out.insert(*id);
            }
            Postings::Many(set) => out.extend(set.iter().copied()),
        }
    }
}
