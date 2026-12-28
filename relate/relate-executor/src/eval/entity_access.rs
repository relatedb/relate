//! The deleted-entity read policy every entity payload reader shares
//! (`n.p`, `labels()`, `type()`, `properties()`, `keys()`, `{.*}`): one
//! classification of a bound entity, the typed refusal a deletion in the
//! current batch raises, the one combinator every refuse/gone/live
//! reader resolves through, and the live label/type reads `labels()`,
//! the label predicates and `type()` share.

use std::sync::Arc;

use relate_core::{Error, Node, Relationship, Result, Value};

use crate::graph::EntityId;
use crate::overlay::{ExecGraph, LiveLabels};

pub(crate) fn reject_deleted_access(graph: &ExecGraph<'_>, v: &Value) -> Result<()> {
    match EntityId::of_value(v) {
        Some(id) => EntityAccess::of(graph, id).refuse_in_batch(),
        None => Ok(()),
    }
}

fn deleted_in_batch(graph: &ExecGraph<'_>, id: EntityId) -> bool {
    id.fold(
        |node| graph.is_deleted_node(node),
        |rel| graph.is_deleted_rel(rel),
    )
}

/// Whether `id` names an entity a committed earlier batch deleted —
/// the one predicate every committed-deletion policy reads (the
/// payload readers' empty form, the write arms' refusal, ADR-1067).
pub(crate) fn committed_deleted(graph: &ExecGraph<'_>, id: EntityId) -> bool {
    id.fold(
        |node| graph.is_committed_deleted_node(node),
        |rel| graph.is_committed_deleted_rel(rel),
    )
}

/// The deleted-entity refusal every batch-deleted read answers — composed
/// over [`EntityId::noun`] with the pinned reader-neutral wording.
fn deleted_access_error(id: EntityId) -> Error {
    Error::deleted_entity_access(format!(
        "cannot access properties of a deleted {}",
        id.noun()
    ))
}

/// The broken-payload refusal every no-entry read answers — the one
/// sentence composed over [`EntityId::noun`], the reader name and the
/// typed id its only inputs.
pub(crate) fn no_store_entry(reader: &str, id: EntityId) -> Error {
    Error::internal(format!("{reader} {} has no store entry", id.noun()))
}

/// Where a bound entity stands for a payload reader (`labels()`, `type()`,
/// `properties()`, `keys()`, `{.*}`): live; deleted by the current batch,
/// which the property readers refuse; or deleted by a committed earlier
/// batch (`CALL { … } IN TRANSACTIONS`), which reads as the empty entity,
/// as Neo4j reads an entity another transaction deleted.
#[derive(Clone, Copy)]
pub(crate) enum EntityAccess {
    Live,
    DeletedInBatch(EntityId),
    CommittedDeleted,
}

impl EntityAccess {
    /// The one classification, cheapest state first, over the entity's
    /// kind-addressed id.
    pub(crate) fn of(graph: &ExecGraph<'_>, id: EntityId) -> Self {
        if deleted_in_batch(graph, id) {
            Self::DeletedInBatch(id)
        } else if committed_deleted(graph, id) {
            Self::CommittedDeleted
        } else {
            Self::Live
        }
    }

    /// Refuse a deletion in the current batch while admitting both live
    /// entities and committed earlier-batch deletions (`n.p`, `n { ... }`):
    /// the one spelling of the batch-only refusal policy.
    pub(crate) fn refuse_in_batch(self) -> Result<()> {
        match self {
            Self::DeletedInBatch(id) => Err(deleted_access_error(id)),
            Self::CommittedDeleted | Self::Live => Ok(()),
        }
    }

    /// The payload-reader combinator over [`Self::of`]: a batch deletion
    /// refuses with `DeletedEntityAccess`, a committed deletion answers
    /// `gone()` — lazy like the live half, so a live read never materializes
    /// the tombstone — and a live entity answers `live()`.
    pub(crate) fn resolve<T>(
        self,
        gone: impl FnOnce() -> T,
        live: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        match self {
            Self::DeletedInBatch(id) => Err(deleted_access_error(id)),
            Self::CommittedDeleted => Ok(gone()),
            Self::Live => live(),
        }
    }
}

/// The live label set every node-label read shares — `labels()` and a
/// label predicate's node arm: the deleted-entity classification
/// resolved through the shared combinator (a batch deletion refuses, a
/// committed deletion answers the empty set), then the overlay's
/// [`LiveLabels`] answer — the overlay-visible set, the value's own set
/// for a virtual entity or an untouched overlay, and the broken-payload
/// refusal for a real id the store holds no entry for. `reader` names
/// the calling read in the broken-payload refusal.
pub(crate) fn read_node_labels(
    graph: &ExecGraph<'_>,
    node: &Node,
    reader: &str,
) -> Result<Arc<Vec<String>>> {
    let id = EntityId::Node(node.id);
    EntityAccess::of(graph, id).resolve(
        || Arc::new(Vec::new()),
        || match graph.live_node_labels(node.id) {
            LiveLabels::Stored(labels) => Ok(Arc::new(labels)),
            LiveLabels::OwnValue => Ok(Arc::clone(node.labels_arc())),
            LiveLabels::NoEntry => Err(no_store_entry(reader, id)),
        },
    )
}

/// The live relationship type every rel-type read shares — `type()` and
/// a label predicate's relationship arm: the deleted-entity
/// classification answered directly (not the shared combinator — this
/// policy keeps a batch deletion's type, as Neo4j keeps answering the
/// type of a relationship its own transaction deleted), with a
/// committed deletion answering the empty form.
pub(crate) fn live_rel_type<'a>(graph: &ExecGraph<'_>, rel: &'a Relationship) -> Option<&'a str> {
    match EntityAccess::of(graph, EntityId::Rel(rel.id)) {
        EntityAccess::DeletedInBatch(_) | EntityAccess::Live => Some(rel.rel_type()),
        EntityAccess::CommittedDeleted => None,
    }
}
