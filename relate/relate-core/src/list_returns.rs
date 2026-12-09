//! The statically-list-returning builtin functions — the type-discipline
//! fact for boolean-position coercion (ADR-0715): a direct call to one of
//! these names in a position that requires a boolean is the compile-time
//! list-coercion refusal (one sentence for every list arm, live 2026.10.2
//! — ADR-0715's Later references records the re-pin), while a
//! dynamically-typed value (a parameter, a property read) keeps the
//! deprecated runtime list-to-boolean conversion.
//!
//! The names mirror the builtin signature registry's non-aggregating
//! `LIST<…>`-returning rows — one table per fact, the two homes pinned
//! together by the executor registry's drift test, the same contract
//! [`crate::arity`]'s shared arity table carries. Aggregations are absent
//! on purpose: their own position rules reject them before any boolean
//! coercion question arises.
//!
//! The same subject's argument-decided half lives here too: the one
//! list-argument return classifier ([`list_return`]) — the returns the
//! reference types during semantic analysis from the argument's own
//! list kind, [`ListReturn::decorate`] owning how — whose rows are the
//! module's other table, `LIST_RETURNS`, its `Decorated` members
//! exactly the names `LIST_RETURNING` carries: an overlap the drift
//! test below pins.

use crate::StaticArgKind;

/// The statically-list-returning builtin names, lower-case: the reference
/// compile-time/runtime split is exactly "the return type is knowable at
/// compile time", and these are the names whose catalog-declared return
/// type is a list.
const LIST_RETURNING: &[&str] = &[
    "allshortestpaths",
    "coll.distinct",
    "coll.flatten",
    "coll.insert",
    "coll.remove",
    "coll.sort",
    "coll.zip",
    "graph.names",
    "keys",
    "labels",
    "nodes",
    "range",
    "relationships",
    "split",
    "tail",
    "tobooleanlist",
    "tofloatlist",
    "tointegerlist",
    "tostringlist",
];

/// The classifier's own rows, the same shape as `LIST_RETURNING`
/// beside it — the module's one vocabulary, so the classifier, its
/// consumers and the drift test below all read the same table:
/// `head`/`last` answer the argument's element, `tail` its own
/// decorated list.
const LIST_RETURNS: &[(&str, ListReturn)] = &[
    ("head", ListReturn::Element),
    ("last", ListReturn::Element),
    ("tail", ListReturn::Decorated),
];

/// Whether a builtin call's declared return type is a list: the front's
/// static boolean-position rule reads this one fact (names arrive
/// lower-cased — the same convention [`crate::arity::builtin_arity`]'s
/// callers apply).
pub fn builtin_returns_list(name: &str) -> bool {
    LIST_RETURNING.contains(&name)
}

/// The table itself, for the executor registry's drift test — the one
/// reader that pins this table to the signature registry's
/// `LIST<…>`-returning rows (ADR-0715's shared-fact contract).
pub fn list_returning_names() -> &'static [&'static str] {
    LIST_RETURNING
}

/// How a call's return derives from its one list argument — the
/// argument-decided returns the reference types during semantic
/// analysis: the argument's element (`head([1])` is an Integer) for
/// `head`/`last`, the argument's own decorated list (`tail(['a'])` is
/// a `List<String>`) for `tail`. Lower-case names, the same convention
/// [`builtin_returns_list`]'s callers apply; the one classifier every
/// consumer (the front's call typing, the hit veto's pin-model fold)
/// matches, so the two list-argument returns are spelled once.
pub fn list_return(name: &str) -> Option<ListReturn> {
    LIST_RETURNS
        .iter()
        .find(|(listed, _)| *listed == name)
        .map(|(_, class)| *class)
}

/// The one list-argument return classifier's answer: the argument's
/// element, or the argument's own decorated list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListReturn {
    /// The one list argument's uniform element (`head`/`last`).
    Element,
    /// The one list argument's own element-decorated list (`tail`).
    Decorated,
}

impl ListReturn {
    /// The return the rule spells for the argument's one element kind:
    /// the element itself, or the argument's own element-decorated
    /// list — the one home of the `Element`/`Decorated` distinction,
    /// so every consumer spells the return through it instead of
    /// re-matching the variants.
    pub fn decorate(self, element: StaticArgKind) -> StaticArgKind {
        match self {
            Self::Element => element,
            Self::Decorated => element.decorated(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The table is the drift-test's asserted set — pin its size so a
    /// silent partial build or a bad edit fails here first.
    #[test]
    fn the_table_carries_every_registry_list_row() {
        assert_eq!(LIST_RETURNING.len(), 19, "{:?}", LIST_RETURNING);
        assert!(builtin_returns_list("tail"));
        assert!(!builtin_returns_list("tostring"));
    }

    /// The classifier's decorated rows are exactly its list-returning
    /// members — `tail` returns a list, so the two facts the module
    /// carries about it cannot drift apart.
    #[test]
    fn the_decorated_returns_are_the_tables_list_returning_members() {
        for (name, class) in LIST_RETURNS {
            assert_eq!(
                builtin_returns_list(name),
                *class == ListReturn::Decorated,
                "{name}"
            );
        }
    }
}
