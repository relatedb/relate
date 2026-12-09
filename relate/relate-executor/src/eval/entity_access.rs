//! The deleted-entity read policy every entity payload reader shares
//! (`n.p`, `labels()`, `type()`, `properties()`, `keys()`, `{.*}`): one
//! classification of a bound entity, and the typed refusal a deletion in
//! the current batch raises.

use relate_core::{Error, NodeId, RelId, Result, Value};

use crate::overlay::ExecGraph;

pub(crate) fn reject_deleted_access(graph: &ExecGraph<'_>, v: &Value) -> Result<()> {
    match EntityKind::of(v) {
        Some(kind) if kind.deleted_in_batch(graph) => Err(kind.deleted_access_error()),
        _ => Ok(()),
    }
}

/// The one entity-kind dispatch of this module: a bound node or
/// relationship id, and the graph predicates and refusal each kind names.
#[derive(Clone, Copy)]
enum EntityKind {
    Node(NodeId),
    Rel(RelId),
}

impl EntityKind {
    fn of(v: &Value) -> Option<Self> {
        match v {
            Value::Node(n) => Some(Self::Node(n.id)),
            Value::Relationship(r) => Some(Self::Rel(r.id)),
            _ => None,
        }
    }

    fn deleted_in_batch(self, graph: &ExecGraph<'_>) -> bool {
        match self {
            Self::Node(id) => graph.is_deleted_node(id),
            Self::Rel(id) => graph.is_deleted_rel(id),
        }
    }

    fn committed_deleted(self, graph: &ExecGraph<'_>) -> bool {
        match self {
            Self::Node(id) => graph.is_committed_deleted_node(id),
            Self::Rel(id) => graph.is_committed_deleted_rel(id),
        }
    }

    fn deleted_access_error(self) -> Error {
        Error::deleted_entity_access(match self {
            Self::Node(_) => "cannot access properties of a deleted node",
            Self::Rel(_) => "cannot access properties of a deleted relationship",
        })
    }
}

/// Where a bound entity stands for a payload reader (`labels()`, `type()`,
/// `properties()`, `keys()`, `{.*}`): live; deleted by the current batch,
/// which the property readers refuse; or deleted by a committed earlier
/// batch (`CALL { … } IN TRANSACTIONS`), which reads as the empty entity,
/// as Neo4j reads an entity another transaction deleted.
pub(crate) enum EntityAccess {
    Live,
    DeletedInBatch(Error),
    CommittedDeleted,
}

impl EntityAccess {
    /// The one classification, cheapest state first.
    pub(crate) fn of(graph: &ExecGraph<'_>, v: &Value) -> Self {
        match EntityKind::of(v) {
            Some(kind) if kind.deleted_in_batch(graph) => {
                Self::DeletedInBatch(kind.deleted_access_error())
            }
            Some(kind) if kind.committed_deleted(graph) => Self::CommittedDeleted,
            _ => Self::Live,
        }
    }

    /// The property-reader policy over [`Self::of`]: a batch deletion
    /// refuses with `DeletedEntityAccess`, a committed deletion answers
    /// `gone`, a live entity answers `live()`.
    pub(crate) fn read<T>(
        graph: &ExecGraph<'_>,
        v: &Value,
        gone: T,
        live: impl FnOnce() -> T,
    ) -> Result<T> {
        match Self::of(graph, v) {
            Self::DeletedInBatch(refusal) => Err(refusal),
            Self::CommittedDeleted => Ok(gone),
            Self::Live => Ok(live()),
        }
    }
}
