//! The redo slice one write boundary classifies (ADR-0172 §1): the ops
//! since the last validation, classified once per boundary and read by
//! both boundary validators — the constraint validation's own reading
//! (ADR-0172) and the range-index key-size limit's (ADR-0764). The
//! struct lives here, between its two consumers, so the shared
//! classification is neither consumer's private state.

use std::collections::{BTreeSet, HashSet};

use relate_core::{NodeId, RelId};

use crate::redo::RedoOp;

/// The redo ops one write boundary re-checks, classified (ADR-0172 §1).
/// The touched-entity sets and the constraint-specific facts are
/// `pub(super)`: the two boundary validators read them through this one
/// spelling, each its own reading of the shared classification.
#[derive(Default)]
pub(super) struct ValidationSlice {
    /// Number of ops in the slice; zero means nothing to validate.
    pub(super) ops: usize,
    pub(super) nodes: BTreeSet<NodeId>,
    pub(super) rels: BTreeSet<RelId>,
    /// Nodes that lost a label: the start/end of relationships whose
    /// endpoint-label constraint they may now break.
    pub(super) label_loss: BTreeSet<NodeId>,
    /// Constraints created (or given an enforced label) in the slice.
    pub(super) recheck: HashSet<String>,
    /// A `SetCurrentGraphType` re-derived every enforced label.
    pub(super) recheck_enforced_label_kinds: bool,
}

impl ValidationSlice {
    pub(super) fn classify(ops: &[RedoOp]) -> Self {
        let mut slice = Self {
            ops: ops.len(),
            ..Self::default()
        };
        for op in ops {
            match op {
                RedoOp::CreateNode { id, .. }
                | RedoOp::AddLabels { id, .. }
                | RedoOp::SetNodeProp { id, .. }
                | RedoOp::RemoveNodeProp { id, .. } => {
                    slice.nodes.insert(*id);
                }
                RedoOp::RemoveLabels { id, .. } => {
                    slice.nodes.insert(*id);
                    slice.label_loss.insert(*id);
                }
                RedoOp::CreateRel { id, .. }
                | RedoOp::SetRelProp { id, .. }
                | RedoOp::RemoveRelProp { id, .. } => {
                    slice.rels.insert(*id);
                }
                RedoOp::CreateConstraint { name, .. } => {
                    slice.recheck.insert(name.clone());
                }
                RedoOp::CatalogDerivedConstraint { constraint } => {
                    slice.recheck.insert(constraint.name.clone());
                }
                RedoOp::SetCurrentGraphType { .. } => slice.recheck_enforced_label_kinds = true,
                // A deletion can never introduce a violation; the other
                // catalog ops and pull identities touch no entity.
                RedoOp::DeleteNode { .. }
                | RedoOp::DeleteRel { .. }
                | RedoOp::CreateIndex { .. }
                | RedoOp::DropIndex { .. }
                | RedoOp::DropConstraint { .. }
                | RedoOp::CatalogIndexDetail { .. }
                | RedoOp::PutDatabase { .. }
                | RedoOp::DropDatabase { .. }
                | RedoOp::PutGraphType { .. }
                | RedoOp::PullIdentityPut { .. }
                | RedoOp::OntologySet { .. }
                | RedoOp::OntologyDrop { .. } => {}
            }
        }
        slice
    }

    /// Whether any entity the slice touched stays for a validator to
    /// read — the entity-emptiness fact the two boundary validators ask
    /// beside the fields it derives from.
    pub(super) fn touches_entities(&self) -> bool {
        !(self.nodes.is_empty() && self.rels.is_empty())
    }
}
