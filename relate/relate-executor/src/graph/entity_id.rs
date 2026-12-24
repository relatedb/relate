//! The kind-addressed entity id ([`EntityId`]): an id alone does not
//! say whether it names a node or a relationship, so every
//! kind-dependent decision takes this pair rather than a bare id
//! beside a separate selector. Split from `graph/mod.rs` when its
//! noun projection joined (the module root's last headroom before the
//! 1k-line rule), the enum's one home beside every other graph
//! vocabulary's.

use std::sync::Arc;

use relate_core::{NodeId, PropertyMap, RelId, Value};

/// A live entity addressed by kind: an id alone does not say whether it names
/// a node or a relationship, so every kind-dependent decision takes this pair
/// rather than a bare id beside a separate selector. The maintained
/// constraint-key map stores its holders as one (`graph/constraint_keys`) and
/// the overlay's delete accounting nets a create per kind (`overlay/writes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum EntityId {
    Node(NodeId),
    Rel(RelId),
}

impl EntityId {
    /// The bound entity's kind-addressed id paired with its own property
    /// map, when `v` is a node or relationship; `None` for any other value.
    pub(crate) fn of_value_with_props(v: &Value) -> Option<(Self, &Arc<PropertyMap>)> {
        match v {
            Value::Node(n) => Some((Self::Node(n.id), n.properties_arc())),
            Value::Relationship(r) => Some((Self::Rel(r.id), r.properties_arc())),
            _ => None,
        }
    }

    /// The bound node or relationship a value names, as the graph's one
    /// kind-addressed id; `None` for any other value.
    pub(crate) fn of_value(v: &Value) -> Option<Self> {
        Self::of_value_with_props(v).map(|(id, _)| id)
    }

    /// Dispatch one kind-dependent operation over this id — the one
    /// `Node`/`Rel` fold every entity-kind reader composes over so no
    /// caller re-spells the two-arm match.
    pub(crate) fn fold<T>(
        self,
        on_node: impl FnOnce(NodeId) -> T,
        on_rel: impl FnOnce(RelId) -> T,
    ) -> T {
        match self {
            Self::Node(id) => on_node(id),
            Self::Rel(id) => on_rel(id),
        }
    }

    /// The entity's noun — the one kind→word mapping every sentence
    /// about an entity composes over (the deleted-access refusal, the
    /// no-store-entry refusal), so no two sentences spell it apart.
    pub(crate) fn noun(self) -> &'static str {
        self.fold(|_| "node", |_| "relationship")
    }
}
