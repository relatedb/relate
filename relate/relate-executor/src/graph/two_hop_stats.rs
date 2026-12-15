//! Exact two-hop (Markov-2) middle-node path counts, computed from the sealed
//! adjacency spans at seal/compaction (`compact_adjacency_at_watermark`) and
//! wholesale rebuild (`rebuild_degree_stats`).
//!
//! For every live middle node `m` with incoming per-type degrees `d_in(m, t1)`
//! and outgoing per-type degrees `d_out(m, t2)`, the exact two-hop counts are:
//! - [`TwoHopShape::InOut`]: `∑_m d_in(m, t1) * d_out(m, t2)`
//! - [`TwoHopShape::OutOut`]: `∑_m d_out(m, t1) * d_out(m, t2)`
//! - [`TwoHopShape::InIn`]: `∑_m d_in(m, t1) * d_in(m, t2)`
//!
//! Each shape is accumulated both unlabeled (`mid_label: None`, all live nodes)
//! and per label carried by `m` (`mid_label: Some(label_id)`).
//!
//! Table size is strictly bounded by [`MAX_TWO_HOP_ENTRIES`] so pathological
//! schemas with thousands of labels or relationship types cannot grow memory
//! without bound. When the cap is reached, `truncated` is set and lookups for
//! keys absent from the table return `None` rather than falsely claiming `0`.

use std::collections::HashMap;

use relate_core::NodeId;
use relate_names::RelTypeId;
use relate_planner::TwoHopShape;

use super::rebuild::LabelCache;
use super::{live_version, Graph};

/// Hard upper bound on entries retained in [`TwoHopTable`]. Covers realistic
/// schemas (e.g. LDBC SNB has ~100–300 non-zero entries) with ample margin
/// while bounding worst-case memory to ~200 KiB.
pub(super) const MAX_TWO_HOP_ENTRIES: usize = 4096;

/// Per-node cap on distinct incident relationship types (`in_degs.len() +
/// out_degs.len()`). A node exceeding this aborts accumulation immediately
/// rather than executing an `O(T^2)` inner loop.
pub(super) const MAX_TWO_HOP_NODE_TYPES: usize = 64;

/// Per-node cap on labels carried by a single middle node. A node exceeding
/// this aborts accumulation immediately rather than multiplying inner-loop
/// work by `O(L)`.
pub(super) const MAX_TWO_HOP_NODE_LABELS: usize = 32;

/// Canonical lookup key in [`TwoHopTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct TwoHopKey {
    shape: TwoHopShape,
    mid_label: Option<relate_names::LabelId>,
    first_type: RelTypeId,
    second_type: RelTypeId,
}

impl TwoHopKey {
    /// Canonicalize symmetric shapes ([`TwoHopShape::OutOut`] and
    /// [`TwoHopShape::InIn`]) so `(t1, t2)` and `(t2, t1)` share one slot.
    fn new(
        shape: TwoHopShape,
        mid_label: Option<relate_names::LabelId>,
        first_type: RelTypeId,
        second_type: RelTypeId,
    ) -> Self {
        let (first_type, second_type) = match shape {
            TwoHopShape::InOut => (first_type, second_type),
            TwoHopShape::OutOut | TwoHopShape::InIn => {
                if first_type <= second_type {
                    (first_type, second_type)
                } else {
                    (second_type, first_type)
                }
            }
        };
        Self {
            shape,
            mid_label,
            first_type,
            second_type,
        }
    }
}

/// Bounded exact two-hop (Markov-2) middle-node count table.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct TwoHopTable {
    entries: HashMap<TwoHopKey, u128>,
    built: bool,
    truncated: bool,
}

impl TwoHopTable {
    /// Construct an empty, marked-built table ready to accumulate node counts.
    pub(super) fn new_built() -> Self {
        Self {
            entries: HashMap::new(),
            built: true,
            truncated: false,
        }
    }

    /// Whether the table has been populated by a seal or wholesale rebuild.
    pub(super) fn is_built(&self) -> bool {
        self.built
    }

    /// Whether the entry or per-node work cap was hit during build.
    pub(super) fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Number of distinct entries stored in the table.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    fn mark_truncated(&mut self) {
        self.truncated = true;
        // Drop partial prefix sums so callers never observe an undercounted
        // figure after short-circuiting remaining nodes.
        self.entries.clear();
    }

    /// Look up one two-hop count.
    /// - Returns `None` if the table has not been built yet, or if the key is
    ///   absent and the table was truncated.
    /// - Returns `Some(0)` if the table is complete (`!truncated`) and the key
    ///   has no matching two-hop paths.
    pub(super) fn get(
        &self,
        shape: TwoHopShape,
        mid_label: Option<relate_names::LabelId>,
        first_type: RelTypeId,
        second_type: RelTypeId,
    ) -> Option<u128> {
        if !self.built {
            return None;
        }
        let key = TwoHopKey::new(shape, mid_label, first_type, second_type);
        if let Some(&count) = self.entries.get(&key) {
            Some(count)
        } else if self.truncated {
            None
        } else {
            Some(0)
        }
    }

    fn add_entry(&mut self, key: TwoHopKey, delta: u128) {
        if delta == 0 || self.truncated {
            return;
        }
        if let Some(slot) = self.entries.get_mut(&key) {
            *slot = slot.saturating_add(delta);
            return;
        }
        if self.entries.len() >= MAX_TWO_HOP_ENTRIES {
            self.mark_truncated();
            return;
        }
        self.entries.insert(key, delta);
    }

    fn add_for_labels(
        &mut self,
        shape: TwoHopShape,
        labels: &[relate_names::LabelId],
        first_type: RelTypeId,
        second_type: RelTypeId,
        delta: u128,
    ) {
        if delta == 0 || self.truncated {
            return;
        }
        // Record the unlabeled (all-middle-nodes) aggregate first so it has
        // priority if the table ever approaches MAX_TWO_HOP_ENTRIES.
        self.add_entry(TwoHopKey::new(shape, None, first_type, second_type), delta);
        for &label in labels {
            if self.truncated {
                return;
            }
            self.add_entry(
                TwoHopKey::new(shape, Some(label), first_type, second_type),
                delta,
            );
        }
    }

    /// Accumulate one middle node's contributions across all three two-hop
    /// shapes. `in_degs` and `out_degs` must each contain at most one entry per
    /// distinct `type_id` for this node. Short-circuits immediately if the
    /// table is already truncated or the node exceeds per-node type/label caps.
    pub(super) fn record_node(
        &mut self,
        labels: &[relate_names::LabelId],
        in_degs: &[(RelTypeId, u64)],
        out_degs: &[(RelTypeId, u64)],
    ) {
        if self.truncated {
            return;
        }
        if labels.len() > MAX_TWO_HOP_NODE_LABELS
            || in_degs.len().saturating_add(out_degs.len()) > MAX_TWO_HOP_NODE_TYPES
        {
            self.mark_truncated();
            return;
        }
        // InOut: ()-[:t1]->(m)-[:t2]->()
        for &(t1, d_in) in in_degs {
            if d_in == 0 {
                continue;
            }
            for &(t2, d_out) in out_degs {
                if self.truncated {
                    return;
                }
                if d_out == 0 {
                    continue;
                }
                let prod = u128::from(d_in).saturating_mul(u128::from(d_out));
                self.add_for_labels(TwoHopShape::InOut, labels, t1, t2, prod);
            }
        }
        // OutOut: ()<-[:t1]-(m)-[:t2]->() (symmetric: i <= j covers every pair once)
        for (i, &(t1, d1)) in out_degs.iter().enumerate() {
            if d1 == 0 {
                continue;
            }
            for &(t2, d2) in &out_degs[i..] {
                if self.truncated {
                    return;
                }
                if d2 == 0 {
                    continue;
                }
                let prod = u128::from(d1).saturating_mul(u128::from(d2));
                self.add_for_labels(TwoHopShape::OutOut, labels, t1, t2, prod);
            }
        }
        // InIn: ()-[:t1]->(m)<-[:t2]-() (symmetric: i <= j covers every pair once)
        for (i, &(t1, d1)) in in_degs.iter().enumerate() {
            if d1 == 0 {
                continue;
            }
            for &(t2, d2) in &in_degs[i..] {
                if self.truncated {
                    return;
                }
                if d2 == 0 {
                    continue;
                }
                let prod = u128::from(d1).saturating_mul(u128::from(d2));
                self.add_for_labels(TwoHopShape::InIn, labels, t1, t2, prod);
            }
        }
    }

    /// Build a complete [`TwoHopTable`] from the wholesale rebuild's exact
    /// per-`(node, type_id)` out-degree and in-degree maps.
    pub(super) fn from_rebuild<'a>(
        out_parts: impl Iterator<Item = &'a HashMap<(NodeId, RelTypeId), u64>>,
        in_degrees: &HashMap<(NodeId, RelTypeId), u64>,
        labels: &LabelCache,
    ) -> Self {
        #[derive(Default)]
        struct NodeDegrees {
            incoming: Vec<(RelTypeId, u64)>,
            outgoing: Vec<(RelTypeId, u64)>,
        }
        let mut per_node: HashMap<NodeId, NodeDegrees> = HashMap::new();
        for part in out_parts {
            for (&(node, type_id), &deg) in part {
                if deg > 0 {
                    per_node
                        .entry(node)
                        .or_default()
                        .outgoing
                        .push((type_id, deg));
                }
            }
        }
        for (&(node, type_id), &deg) in in_degrees {
            if deg > 0 {
                per_node
                    .entry(node)
                    .or_default()
                    .incoming
                    .push((type_id, deg));
            }
        }
        let mut table = Self::new_built();
        for (node, degs) in &per_node {
            if table.is_truncated() {
                break;
            }
            let node_labels = labels.get(*node);
            table.record_node(node_labels, &degs.incoming, &degs.outgoing);
        }
        table
    }
}

impl Graph {
    /// Recompute the exact two-hop (Markov-2) table from each live node's
    /// adjacency chunk lengths (sealed spans + delta). Called at seal /
    /// compaction (`compact_adjacency_at_watermark`).
    pub fn refresh_two_hop_stats(&self) {
        let mut table = TwoHopTable::new_built();
        let node_ids = self.nodes.keys();
        for node in node_ids {
            if table.is_truncated() {
                break;
            }
            let live_labels = {
                let Some(vers) = self.nodes.get(&node) else {
                    continue;
                };
                let Some(ver) = live_version(&vers) else {
                    continue;
                };
                ver.live.label_ids(&self.interner).to_vec()
            };
            let in_degs = self.in_chunks(node);
            let out_degs = self.out_chunks(node);
            if in_degs.is_empty() && out_degs.is_empty() {
                continue;
            }
            table.record_node(&live_labels, &in_degs, &out_degs);
        }
        *self.two_hop_stats.lock().unwrap() = table;
    }

    /// Whether the two-hop (Markov-2) table has been built by a seal or
    /// wholesale rebuild.
    pub(crate) fn two_hop_stats_ready(&self) -> bool {
        self.two_hop_stats.lock().unwrap().is_built()
    }

    /// Exact two-hop (Markov-2) path count for `(shape, mid_label, first_type,
    /// second_type)`. Returns `None` if unbuilt or truncated for an absent key.
    pub fn pattern_two_hop_count(
        &self,
        shape: TwoHopShape,
        mid_label: Option<relate_names::LabelId>,
        first_type: RelTypeId,
        second_type: RelTypeId,
    ) -> Option<u128> {
        self.two_hop_stats
            .lock()
            .unwrap()
            .get(shape, mid_label, first_type, second_type)
    }
}
