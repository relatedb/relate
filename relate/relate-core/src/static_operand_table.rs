//! The operator-operand typing the reference engine's semantic analysis
//! runs beside the call-argument signatures ([`crate::static_input_table`],
//! whose slot model and decision reader the judgments below share): the
//! `x IN <list>` right operand, the `=~` operands and the per-base rules of
//! a subscript or slice. A statically-known kind of a refused position is
//! the compile-time `Type mismatch` (live Neo4j 2026.11.0, probed per
//! position); a null or undecided kind answers per row. The front's scoped
//! pass and the plan-cache hit veto both read these one judgments, so the
//! cold compile and a cache hit cannot disagree. A private sibling of
//! [`crate::static_input_types`], which re-exports the public surface.

use super::static_input_table::{slot_rejection, INTEGER_SLOT, LIST_SLOT, STRING_SLOT};
use super::static_input_types::StaticArgKind;

/// The `x IN <list>` right operand's compile-time rejection: the
/// expected-type phrase when a statically-known `kind` is not a list
/// (`expected List<T> but was <kind>`, a map-valued caller parameter naming
/// its `MAP | NODE | RELATIONSHIP` union).
pub fn static_in_list_rejection(kind: &StaticArgKind) -> Option<&'static str> {
    slot_rejection(&LIST_SLOT, kind)
}

/// The `=~` operand rejection (either side): the expected-type phrase when
/// a statically-known `kind` is not a string (`expected String but was
/// <kind>`).
pub fn static_regex_operand_rejection(kind: &StaticArgKind) -> Option<&'static str> {
    slot_rejection(&STRING_SLOT, kind)
}

/// The operand of a subscript a fault names — the position whose own
/// static kind is the "actual" the sentence renders.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SubscriptPosition {
    Base,
    Index,
    SliceFrom,
    SliceTo,
}

/// What the reference expected of the faulting operand: a plain kind
/// phrase (`expected List<T> but was Integer`) or a key rule (`list index
/// must be given as Integer, but was String`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SubscriptExpectation {
    Kind(&'static str),
    Key {
        what: &'static str,
        must: &'static str,
    },
}

impl SubscriptExpectation {
    /// The mismatch sentence's detail for an operand of kind `actual`.
    pub fn detail(self, actual: &str) -> String {
        match self {
            Self::Kind(expected) => format!("expected {expected} but was {actual}"),
            Self::Key { what, must } => format!("{what} must be given as {must}, but was {actual}"),
        }
    }
}

/// A subscript's statically-known index shape: a single index, or a slice
/// with its two bounds (`None` for an absent or undecided one).
#[derive(Clone, Copy, Debug)]
pub enum SubscriptIndex<'a> {
    Single(Option<&'a StaticArgKind>),
    Slice {
        from: Option<&'a StaticArgKind>,
        to: Option<&'a StaticArgKind>,
    },
}

/// A subscript fault: the faulting operand and what the reference expected
/// of it.
pub type SubscriptFault = (SubscriptPosition, SubscriptExpectation);

/// A container's key rule: a decided `index` kind outside `accepted` is the
/// index-position fault naming the rule (`what` must be given as `must`).
fn keyed(
    index: Option<&StaticArgKind>,
    accepted: fn(&StaticArgKind) -> bool,
    what: &'static str,
    must: &'static str,
) -> Option<SubscriptFault> {
    index.filter(|kind| !accepted(kind)).map(|_| {
        (
            SubscriptPosition::Index,
            SubscriptExpectation::Key { what, must },
        )
    })
}

fn int_or_null(kind: &StaticArgKind) -> bool {
    matches!(kind, StaticArgKind::Integer | StaticArgKind::Null)
}

fn string_or_null(kind: &StaticArgKind) -> bool {
    matches!(kind, StaticArgKind::String | StaticArgKind::Null)
}

/// The compile-time rejection of `base[index]` for statically-known kinds
/// (live Neo4j 2026.11.0, probed per base kind): a list takes an integer
/// index, a map a string key, a node or relationship a string property
/// key, and only a list slices; every other base (a scalar, a temporal, a
/// point, a vector, a path) is `expected List<T>` for an integer index or
/// a slice and `expected Map, Node or Relationship` for a string key. A
/// null base or index, and every undecided kind (including the
/// `MAP | NODE | RELATIONSHIP` parameter union), answers per row.
pub fn static_subscript_fault(
    base: &StaticArgKind,
    index: SubscriptIndex<'_>,
) -> Option<SubscriptFault> {
    use StaticArgKind as K;
    use SubscriptExpectation::Kind;
    let list = (SubscriptPosition::Base, Kind(LIST_SLOT.expected));
    match (base, index) {
        (K::Null | K::MapLikeParam, _) => None,
        (K::List(_), SubscriptIndex::Single(index)) => {
            keyed(index, int_or_null, "list index", INTEGER_SLOT.expected)
        }
        (K::List(_), SubscriptIndex::Slice { from, to }) => [
            (SubscriptPosition::SliceFrom, from),
            (SubscriptPosition::SliceTo, to),
        ]
        .into_iter()
        .find_map(|(position, bound)| {
            bound
                .filter(|kind| !int_or_null(kind))
                .map(|_| (position, Kind(INTEGER_SLOT.expected)))
        }),
        (K::Map, SubscriptIndex::Single(index)) => {
            keyed(index, string_or_null, "map key", STRING_SLOT.expected)
        }
        (K::Node | K::Relationship, SubscriptIndex::Single(index)) => keyed(
            index,
            string_or_null,
            "node or relationship property key",
            STRING_SLOT.expected,
        ),
        (_, SubscriptIndex::Slice { .. }) | (_, SubscriptIndex::Single(Some(K::Integer))) => {
            Some(list)
        }
        (_, SubscriptIndex::Single(Some(K::String))) => {
            Some((SubscriptPosition::Base, Kind("Map, Node or Relationship")))
        }
        (_, SubscriptIndex::Single(_)) => None,
    }
}
