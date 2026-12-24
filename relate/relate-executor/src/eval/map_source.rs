//! The map-entity operand rule and its read, at the expression tier:
//! `keys()`, `properties()` and a map projection's target classify their
//! operand here once — NULL, a map, a node or a relationship — and read its
//! backing map from that typed classification, so the null policy, the
//! admitted kinds, the type-mismatch sentence, the entity store read and the
//! virtual-entity fallback have one home. Every unadmitted kind lands on the
//! typed mismatch error, never on a null or an empty map; the mismatch arm
//! names no kinds itself — [`camel_value_name`]'s exhaustive match is the
//! one place a new `Value` variant must be named.

use std::sync::Arc;

use relate_core::{camel_value_name, is_virtual_id, Error, PropertyMap, Result, Value};

use super::entity_access::{no_store_entry, EntityAccess};
use crate::graph::EntityId;
use crate::overlay::ExecGraph;

/// A non-null map-entity operand, classified once by [`MapOperand::admit`]
/// (or [`MapOperand::classify`]); its operations are
/// [`MapOperand::reject_deleted`] (whole-operand refusal for map projections)
/// and [`MapOperand::read`] (resolving the backing map).
pub(super) enum MapOperand<'v> {
    Map(&'v Arc<relate_core::ValueMap>),
    Entity {
        id: EntityId,
        own: &'v Arc<PropertyMap>,
        access: EntityAccess,
    },
}

impl<'v> MapOperand<'v> {
    /// The map-entity rule `keys()` and a map projection share: `None` for
    /// NULL (which propagates), the operand for a map or an entity, and
    /// the shared type mismatch for every other kind.
    pub(super) fn admit(graph: &ExecGraph<'_>, v: &'v Value) -> Result<Option<Self>> {
        Self::classify(graph, v, |other| {
            Error::map_entity_mismatch(camel_value_name(other))
        })
    }

    /// The one classification, with the caller's authored rejection for an
    /// unadmitted kind (`properties()` names itself in its own sentence):
    /// the one place a `Value::Node` and a `Value::Relationship` are
    /// distinguished and their deleted-entity access state is derived.
    pub(super) fn classify(
        graph: &ExecGraph<'_>,
        v: &'v Value,
        mismatch: impl FnOnce(&Value) -> Error,
    ) -> Result<Option<Self>> {
        let operand = match v {
            Value::Null => return Ok(None),
            Value::Map(map) => Self::Map(map),
            other => match EntityId::of_value_with_props(other) {
                Some((id, own)) => Self::Entity {
                    id,
                    own,
                    access: EntityAccess::of(graph, id),
                },
                None => return Err(mismatch(other)),
            },
        };
        Ok(Some(operand))
    }

    /// Whole-operand refusal for a batch-deleted entity (`n { ... }`),
    /// reusing the access state already classified at admission through
    /// [`EntityAccess::refuse_in_batch`].
    pub(super) fn reject_deleted(&self) -> Result<()> {
        match *self {
            Self::Map(_) => Ok(()),
            Self::Entity { access, .. } => access.refuse_in_batch(),
        }
    }

    /// The operand's backing map: a map's own entries, or an entity's
    /// store entry — the one [`MapOperand`] match answering both, the entity
    /// arm handing its carried state to [`entity_backing`].
    pub(super) fn read(&self, graph: &ExecGraph<'_>, reader: &str) -> Result<BackingMap<'v>> {
        match *self {
            Self::Map(map) => Ok(BackingMap(Resolved::Own(map))),
            Self::Entity { id, own, access } => Ok(BackingMap(Resolved::Stored(entity_backing(
                graph, id, own, access, reader,
            )?))),
        }
    }
}

/// One entity operand's backing property map — its carried deleted-entity
/// classification resolved through the shared combinator, then the
/// entity-backing policy over the store read the id selects, taken only in
/// the live arm so a deletion pays none. `reader` names the consumer
/// in the broken-payload refusal.
fn entity_backing(
    graph: &ExecGraph<'_>,
    id: EntityId,
    own: &Arc<PropertyMap>,
    access: EntityAccess,
    reader: &str,
) -> Result<Arc<PropertyMap>> {
    access.resolve(crate::store::empty_properties, || {
        // One id match answers the pair the live read needs: the raw
        // id and the store read the kind selects.
        let (raw, stored) = id.fold(
            |node| (node, graph.node(node).map(|fresh| fresh.into_properties())),
            |rel| (rel, graph.rel(rel).map(|fresh| fresh.into_properties())),
        );
        backing_properties(raw, own, stored).ok_or_else(|| no_store_entry(reader, id))
    })
}

/// A map-entity operand's resolved backing map, read only through
/// [`BackingMap::entries`] or [`BackingMap::into_value`]: which kind it
/// came from stays inside.
pub(super) struct BackingMap<'v>(Resolved<'v>);

/// A map's own entries, or an entity's store entry.
enum Resolved<'v> {
    Own(&'v Arc<relate_core::ValueMap>),
    Stored(Arc<PropertyMap>),
}

impl BackingMap<'_> {
    /// Every `(key, value)` entry, in key order.
    pub(super) fn entries(&self) -> Box<dyn Iterator<Item = (&String, &Value)> + '_> {
        match &self.0 {
            Resolved::Own(map) => Box::new(map.iter()),
            Resolved::Stored(map) => Box::new(map.iter()),
        }
    }

    /// The map as the value `properties()` returns: a map operand is shared
    /// as-is, a store entry converts through the canonical
    /// [`PropertyMap`] → map conversion.
    pub(super) fn into_value(self) -> Value {
        match self.0 {
            Resolved::Own(map) => Value::Map(Arc::clone(map)),
            Resolved::Stored(map) => Value::map(relate_core::ValueMap::from(&*map)),
        }
    }
}

/// CIP-257: the property map that backs an entity's reads. A virtual entity
/// — a synthesized value with a negative id and no store entry — carries its
/// own map; every other entity reads the store entry `stored` returns.
/// `None` means the value names an entry the store does not have.
///
/// The one policy behind `properties()` and `keys()`: `keys()` reads the
/// keys of the very map `properties()` returns, so a virtual entity can
/// never report one map's values under another map's keys.
fn backing_properties(
    id: i64,
    own: &Arc<PropertyMap>,
    stored: Option<Arc<PropertyMap>>,
) -> Option<Arc<PropertyMap>> {
    stored.or_else(|| is_virtual_id(id).then(|| Arc::clone(own)))
}

/// [`backing_properties`]' single-key sibling for a property read, which
/// must not materialize the whole map: the own-map fallback applies only to
/// a virtual entity, so a real id reads the store alone.
pub(super) fn virtual_own_prop(id: i64, own: &PropertyMap, key: &str) -> Option<Value> {
    is_virtual_id(id).then(|| own.get(key).cloned()).flatten()
}
