//! The write scratch's redo log (ADR-0016) with the indexes over it
//! that ADR-0172 adds: the positions of its catalog ops (§8) and the
//! constraint-validation cursor (§1, ADR-0173) — plus the catalog
//! fingerprint the cursor's validations ran against (ADR-0174).
//!
//! Validation protocol (ADR-0173): read [`RedoLog::unvalidated`], classify
//! and check that slice, and call [`RedoLog::mark_validated`] with its end
//! only after the check returned `Ok`. A failed check leaves the slice
//! unvalidated, so checking the same log again fails again. The
//! fingerprint follows the same protocol: it is remembered only after a
//! validation returned `Ok` (ADR-0174).

use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::sync::Arc;

use relate_catalog::ConstraintDef;
use relate_core::{NodeId, PropertyMap};

use crate::redo::RedoOp;

/// In-log record. A create node is the common case and stays inline: id
/// plus two `Arc`s. Every other op, including catalog ops whose variants
/// make `RedoOp` 160 bytes, is boxed so a create does not reserve a
/// catalog-sized slot.
#[derive(Clone, Debug)]
enum LiveRedo {
    CreateNode {
        id: NodeId,
        labels: Arc<Vec<String>>,
        properties: Arc<PropertyMap>,
    },
    Other(Box<RedoOp>),
}

impl LiveRedo {
    fn from_op(op: RedoOp) -> Self {
        match op {
            RedoOp::CreateNode {
                id,
                labels,
                properties,
            } => Self::CreateNode {
                id,
                labels,
                properties,
            },
            other => Self::Other(Box::new(other)),
        }
    }

    fn to_op(&self) -> RedoOp {
        match self {
            Self::CreateNode {
                id,
                labels,
                properties,
            } => RedoOp::CreateNode {
                id: *id,
                labels: Arc::clone(labels),
                properties: Arc::clone(properties),
            },
            Self::Other(op) => RedoOp::clone(op),
        }
    }

    fn mentions(&self, wanted: crate::redo::CatalogName<'_>) -> bool {
        match self {
            // Create nodes stay inline. Their names are the labels and
            // property keys; reading them here avoids rebuilding the op.
            Self::CreateNode {
                labels, properties, ..
            } => match wanted {
                crate::redo::CatalogName::Label(name) => labels.iter().any(|label| label == name),
                crate::redo::CatalogName::RelType(_) => false,
                crate::redo::CatalogName::PropertyKey(name) => properties.contains_key(name),
            },
            Self::Other(op) => op.catalog_names().contains(&wanted),
        }
    }

    fn into_op(self) -> RedoOp {
        match self {
            Self::CreateNode {
                id,
                labels,
                properties,
            } => RedoOp::CreateNode {
                id,
                labels,
                properties,
            },
            Self::Other(op) => *op,
        }
    }
}

/// The constraint catalog one successful validation ran against
/// (ADR-0174): every constraint's definition and derived enforced label,
/// in constraint-name order (the `named_constraints()` order).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ValidatedCatalog {
    /// The effective definition per constraint, in name order (its enforced
    /// label is resolved into the row).
    entries: Vec<ConstraintDef>,
}

impl ValidatedCatalog {
    pub(crate) fn new(entries: Vec<ConstraintDef>) -> Self {
        Self { entries }
    }

    /// The names of this catalog's constraints that are new or changed
    /// (definition or enforced label) since `remembered` (ADR-0174):
    /// they join the next validation's recheck set. A constraint only in
    /// `remembered` was dropped; it cannot be violated and needs nothing.
    pub(crate) fn new_or_changed_since(&self, remembered: &Self) -> HashSet<String> {
        let before: std::collections::HashMap<&str, &ConstraintDef> = remembered
            .entries
            .iter()
            .map(|def| (def.name.as_str(), def))
            .collect();
        self.entries
            .iter()
            .filter(|def| before.get(def.name.as_str()).is_none_or(|old| *old != *def))
            .map(|def| def.name.clone())
            .collect()
    }
}

/// The mutable validation and fold floor state captured in [`RedoCursor`]
/// and restored on rollback.
#[derive(Clone, Debug, Default)]
struct RedoState {
    validated: usize,
    validated_catalog: Option<ValidatedCatalog>,
    /// Operations before `fold_floor` cannot be folded into (already sealed by
    /// validation, cursor capture, or catalog ops).
    ///
    /// In the live log, `fold_floor` tracks the active fold boundary.
    /// In a captured [`RedoCursor`], it preserves the floor as of cursor capture
    /// (before [`RedoLog::cursor`] seals it to `ops.len()`), so that on
    /// [`RedoLog::restore_cursor`], foldability is restored for ops created before
    /// that boundary.
    fold_floor: usize,
    /// Workspace bytes billed for property maps copied or grown in place by
    /// folding `SetNodeProp` into a `CreateNode` (restored on rollback).
    folded_prop_bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct RedoLog {
    ops: Vec<LiveRedo>,
    /// Ascending positions in `ops` of the catalog ops
    /// ([`RedoOp::is_catalog`]), so schema overlays replay only those.
    catalog: Vec<usize>,
    state: RedoState,
    /// Maps each still-foldable `CreateNode` `NodeId` to its index in `ops`.
    created_nodes: HashMap<NodeId, usize>,
}

impl RedoLog {
    fn seal_foldable(&mut self) {
        self.state.fold_floor = self.ops.len();
        self.created_nodes.clear();
    }

    fn foldable_create_props(&mut self, id: NodeId) -> Option<&mut Arc<PropertyMap>> {
        let &idx = self.created_nodes.get(&id)?;
        debug_assert!(
            idx >= self.state.fold_floor,
            "created_nodes index {idx} below fold_floor {}",
            self.state.fold_floor
        );
        let Some(LiveRedo::CreateNode { properties, .. }) = self.ops.get_mut(idx) else {
            panic!("created_nodes index {idx} must point at its CreateNode");
        };
        Some(properties)
    }

    /// Returns the `NodeId` whose foldable `CreateNode` entry must be retired
    /// when `op` is appended without folding (a delete, property removal, or
    /// null property set): retiring the entry prevents a later `SetNodeProp`
    /// from folding ahead of the removal and replaying out of order.
    fn retires_fold_target(op: &RedoOp) -> Option<NodeId> {
        match op {
            RedoOp::DeleteNode { id } | RedoOp::RemoveNodeProp { id, .. } => Some(*id),
            RedoOp::SetNodeProp { id, value, .. } if value.is_null() => Some(*id),
            _ => None,
        }
    }

    /// Single per-op maintenance rule for `created_nodes`, shared by `push`
    /// and `restore_cursor`'s suffix rebuild.
    fn index_created_node(created_nodes: &mut HashMap<NodeId, usize>, idx: usize, live: &LiveRedo) {
        match live {
            LiveRedo::CreateNode { id, .. } => {
                created_nodes.insert(*id, idx);
            }
            LiveRedo::Other(op) => {
                if let Some(id) = Self::retires_fold_target(op.as_ref()) {
                    created_nodes.remove(&id);
                }
            }
        }
    }

    /// Attempt to fold an additive (`!value.is_null()`) `SetNodeProp` into the
    /// node's unsealed `CreateNode`. Null sets and `RemoveNodeProp` are never
    /// folded so `RedoLog::mentions(PropertyKey)` never drops a key mention
    /// and subsequent sets cannot reorder ahead of a removal.
    fn try_fold(&mut self, op: RedoOp) -> Option<RedoOp> {
        match op {
            RedoOp::SetNodeProp { id, key, value } if !value.is_null() => {
                if let Some(properties) = self.foldable_create_props(id) {
                    let was_shared = Arc::strong_count(properties) > 1;
                    let props = Arc::make_mut(properties);
                    let before = if was_shared {
                        0
                    } else {
                        crate::workspace::created_property_bytes(props)
                    };
                    props.insert(key, value);
                    let after = crate::workspace::created_property_bytes(props);
                    self.state.folded_prop_bytes = self
                        .state
                        .folded_prop_bytes
                        .saturating_add(after.saturating_sub(before));
                    None
                } else {
                    Some(RedoOp::SetNodeProp { id, key, value })
                }
            }
            other => Some(other),
        }
    }

    pub(super) fn push(&mut self, op: RedoOp) {
        let Some(op) = self.try_fold(op) else {
            return;
        };

        let is_catalog = op.is_catalog();
        let idx = self.ops.len();
        let live = LiveRedo::from_op(op);
        Self::index_created_node(&mut self.created_nodes, idx, &live);
        self.ops.push(live);
        if is_catalog {
            self.catalog.push(idx);
            self.seal_foldable();
        }
    }

    /// Bytes of the reserved redo buffer. Create slots are the compact
    /// record; the buffer is what stays resident while the statement runs.
    pub(super) fn reserved_bytes(&self) -> u64 {
        self.ops.capacity() as u64 * size_of::<LiveRedo>() as u64
            + self.created_nodes.capacity() as u64
                * (size_of::<NodeId>() + size_of::<usize>()) as u64
            + self.state.folded_prop_bytes
    }

    pub(super) fn len(&self) -> usize {
        self.ops.len()
    }

    /// Hand over every op and reset the catalog positions and the cursor.
    pub(super) fn take(&mut self) -> Vec<RedoOp> {
        std::mem::take(self)
            .ops
            .into_iter()
            .map(LiveRedo::into_op)
            .collect()
    }

    /// The logged ops in commit order. Materialized for validation and
    /// batch commit; the resident log stays [`LiveRedo`].
    pub(super) fn materialize(&self) -> Vec<RedoOp> {
        self.ops.iter().map(LiveRedo::to_op).collect()
    }

    /// Whether any logged op mentions `wanted`. Create nodes are read in
    /// place; every other op is borrowed, so a catalog check does not
    /// rebuild the log.
    pub(super) fn mentions(&self, wanted: crate::redo::CatalogName<'_>) -> bool {
        self.ops.iter().any(|live| live.mentions(wanted))
    }

    /// The catalog ops, in log order (ADR-0172 §8).
    pub(super) fn catalog_ops(&self) -> impl Iterator<Item = &RedoOp> {
        self.catalog.iter().filter_map(|&i| match &self.ops[i] {
            LiveRedo::Other(op) => Some(op.as_ref()),
            LiveRedo::CreateNode { .. } => None,
        })
    }

    /// The last ontology op in the log, in commit order (ADR-0667): the
    /// pending document state the ontology readers overlay on the
    /// committed capture — the statement's or transaction's own last
    /// `set`/`drop` outranks the capture, exactly as the commit pipeline's
    /// last-op-wins rule. `None` when the log holds no ontology op. Read
    /// in place: only the last op is classified, never the log rebuilt.
    pub(super) fn last_ontology_op(&self) -> Option<crate::redo::OntologyOp<'_>> {
        self.ops.iter().rev().find_map(|live| match live {
            LiveRedo::Other(op) => op.ontology_op(),
            LiveRedo::CreateNode { .. } => None,
        })
    }

    /// The ops at or after `from`, materialized. `None` when `from` is past
    /// the end — a broken cursor, never an empty read: the one caller (the
    /// commit-cap tally) refuses it, because reading it as nothing would
    /// silently undercount. `from == len` is an ordinary empty delta.
    ///
    /// Reads never advance the fold floor: the immutability frontier is
    /// sealed exclusively by mutating boundaries ([`Self::cursor`],
    /// [`Self::mark_validated`], and catalog ops).
    pub(super) fn ops_since(&self, from: usize) -> Option<Vec<RedoOp>> {
        (from <= self.ops.len()).then(|| self.ops[from..].iter().map(LiveRedo::to_op).collect())
    }

    /// The ops appended after `cursor` — the ones a rollback to it would drop.
    /// The cursor's position is always within the live vec (it came from this
    /// log, which only grows between a cursor and its [`Self::restore_cursor`]),
    /// so the read never refuses.
    pub(super) fn ops_after(&self, cursor: &RedoCursor) -> Vec<RedoOp> {
        self.ops_since(cursor.len)
            .expect("a rollback cursor is within the live redo log")
    }

    /// The ops appended since the last [`Self::mark_validated`], and the log
    /// position just past them: the `end` to mark once they validate.
    pub(super) fn unvalidated(&self) -> (Vec<RedoOp>, usize) {
        debug_assert!(
            self.state.validated <= self.ops.len(),
            "validation cursor {} past the redo log ({} ops)",
            self.state.validated,
            self.ops.len()
        );
        (
            self.ops[self.state.validated..]
                .iter()
                .map(LiveRedo::to_op)
                .collect(),
            self.ops.len(),
        )
    }

    /// Advance the validation cursor to `end`, a position
    /// [`Self::unvalidated`] returned, after that slice validated `Ok`.
    pub(super) fn mark_validated(&mut self, end: usize) {
        debug_assert!(
            self.state.validated <= end && end <= self.ops.len(),
            "mark_validated({end}) outside {}..={}",
            self.state.validated,
            self.ops.len()
        );
        self.state.validated = end;
        self.seal_foldable();
    }

    /// The catalog the last successful validation ran against (ADR-0174).
    pub(super) fn validated_catalog(&self) -> Option<&ValidatedCatalog> {
        self.state.validated_catalog.as_ref()
    }

    /// Remember `catalog` as what the scratch's validations have checked,
    /// after one returned `Ok` (ADR-0174) — the validate-then-mark
    /// protocol of [`Self::mark_validated`].
    pub(super) fn remember_validated_catalog(&mut self, catalog: ValidatedCatalog) {
        self.state.validated_catalog = Some(catalog);
    }

    /// Cursor a rollback restores. The op vec stays with the live log so a
    /// failed `CALL { … } IN TRANSACTIONS` batch does not keep a second
    /// copy — and so per-batch capture is O(1) in the accumulated ops, not
    /// a quadratic by-value copy on the no-sink path where each batch
    /// re-captures over an ever-growing log.
    pub(super) fn cursor(&mut self) -> RedoCursor {
        let prev_state = self.state.clone();
        self.seal_foldable();
        RedoCursor {
            len: self.ops.len(),
            state: prev_state,
        }
    }

    /// Drop ops appended after `cursor` and put the catalog index and
    /// validation mark back. Id allocation is not part of the log. The
    /// truncation's size is deliberately not reported: the rollback image
    /// already holds the scratch's applied-change count
    /// ([`super::scratch::StatementState`]), so nothing derives it from the
    /// cursor again.
    pub(super) fn restore_cursor(&mut self, cursor: RedoCursor) {
        // A cursor comes from this log and the log only grows within a batch,
        // so its position is always within the live op vec. A breach is a
        // rollback contract break, not a smaller rollback: `truncate` would
        // silently drop nothing and leave the failed batch's ops in the log,
        // so it fails loudly here instead.
        assert!(
            cursor.len <= self.ops.len(),
            "rollback cursor {} past the redo log ({} ops)",
            cursor.len,
            self.ops.len()
        );
        self.ops.truncate(cursor.len);
        self.state = cursor.state;
        self.catalog.retain(|&i| i < cursor.len);

        // Rebuild `created_nodes` from the foldable suffix `ops[fold_floor..]`
        // so a rolled-back delete/remove restores its fold entry and `created_nodes`
        // stays exact.
        assert!(
            self.state.fold_floor <= self.ops.len(),
            "restored fold_floor {} past the redo log ({} ops)",
            self.state.fold_floor,
            self.ops.len()
        );
        self.created_nodes.clear();
        let start = self.state.fold_floor;
        for (rel_idx, live) in self.ops[start..].iter().enumerate() {
            Self::index_created_node(&mut self.created_nodes, start + rel_idx, live);
        }
    }
}

/// Pre-batch redo position. Owned separately from [`RedoLog::ops`] so
/// restoring it truncates the live log instead of swapping in a clone.
#[derive(Clone, Debug)]
pub(super) struct RedoCursor {
    len: usize,
    state: RedoState,
}

#[cfg(test)]
mod tests;
