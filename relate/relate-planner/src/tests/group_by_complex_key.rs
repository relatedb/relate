//! REL8-4015: under an explicit `GROUP BY`, a complex grouping key
//! restated inside an **aggregating** item is an implicit grouping
//! expression — only a variable, a property access, or a static map
//! access on a variable is a recognizable grouping key there. A pattern
//! comprehension joins every outer name its pattern mentions
//! (ADR-0685), so inside an aggregating item it reads the row through
//! that join, and no complex key covers the joined variable. A
//! non-aggregating item's comprehension is the accepted counterpart:
//! it evaluates per group with its anchors unbound, so its anchors read
//! nothing of the row — only its inset expression reads (the map
//! expression, the `WHERE`) answer to the grouping keys. The grouping
//! walk used to classify every comprehension body's anchors at the
//! user-written `COLLECT { … }` site, which binds them fresh under
//! explicit `GROUP BY`, so the joined read never surfaced as a leaf.

use super::*;

/// The ticket repro and its syntactic perturbations: the comprehension
/// key repeated inside the aggregating item — directly, through a
/// `WITH`, through the alias the key resolves to, inside a nested
/// comprehension, and as the emptiness test lowered to an `EXISTS`
/// body — all reject with the joined outer variable named.
#[test]
fn a_repeated_comprehension_key_inside_an_aggregating_item_is_rejected() {
    for src in [
        "MATCH (n1:Genre) \
         RETURN size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) AS c0, \
                (count(*) - 2) * (size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) - 1) AS c2 \
         GROUP BY size([(g:Genre)-[:IN_GENRE]-(n1) | 1])",
        "MATCH (n1:Genre) \
         WITH size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) AS c0, \
              (count(*) - 2) * (size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) - 1) AS c2 \
         GROUP BY size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) \
         RETURN c2",
        "MATCH (n1:Genre) \
         RETURN size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) AS k, \
                count(*) + size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) AS c \
         GROUP BY k",
        "MATCH (n1:Genre) \
         RETURN count(*) + size([(g:Genre)-[:IN_GENRE]-(n1) \
                                 | size([(h)-[:X]-(n1) | 1])]) AS c \
         GROUP BY size([(g:Genre)-[:IN_GENRE]-(n1) | 1])",
        "MATCH (n1:Genre) \
         RETURN (count(*) > 0) AND (size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) > 0) AS c \
         GROUP BY size([(g:Genre)-[:IN_GENRE]-(n1) | 1])",
    ] {
        let err = rejection(src);
        assert!(
            err.contains("AmbiguousAggregationExpression")
                && err.contains("non-grouping sub-expression `n1`"),
            "{src}: expected the n1 implicit-grouping rejection, got {err}"
        );
    }
}

/// The empty grouping set still rejects a bare uncovered variable — but
/// not a non-aggregating comprehension item: its anchors evaluate per
/// group unbound, reading nothing of the row.
#[test]
fn an_empty_grouping_set_rejects_a_variable_but_not_a_comprehension_item() {
    let err = rejection("MATCH (n1:Genre) RETURN n1 AS x, count(*) AS c GROUP BY ()");
    assert!(
        err.contains("AmbiguousAggregationExpression"),
        "expected AmbiguousAggregationExpression, got {err}"
    );
    plan_of(
        "MATCH (n1:Genre) \
         RETURN size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) AS c0, count(*) AS c2 \
         GROUP BY ()",
    );
}

/// A non-aggregating comprehension item stays accepted beside a key its
/// anchor does not match — the key's own variable included — and the
/// comprehension key restated with an offset stays accepted: both
/// evaluate per group with the anchors unbound. An inset read the keys
/// do not cover still rejects.
#[test]
fn a_non_aggregating_comprehension_item_reads_nothing_through_its_anchors() {
    for src in [
        // the anchor's variable is the key's base, the key a property
        "MATCH (n1:Genre) \
         RETURN n1.name AS c0, count(*) AS c2, size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) AS k \
         GROUP BY n1.name",
        // the comprehension key restated with an offset
        "MATCH (n1:Genre) \
         RETURN size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) + 1 AS s, count(*) AS c \
         GROUP BY size([(g:Genre)-[:IN_GENRE]-(n1) | 1])",
        // an inset read the key does cover
        "MATCH (n1:Genre) \
         RETURN n1.name AS c0, count(*) AS c2, size([(g:Genre)-[:IN_GENRE]-(p) WHERE p.name = n1.name | p]) AS k \
         GROUP BY n1.name",
    ] {
        plan_of(src);
    }
    // an inset read (the map expression) no key covers still rejects,
    // however complex the key
    let err = rejection(
        "MATCH (n1:Genre) \
         RETURN [(g:Genre)-[:IN_GENRE]-(p) | n1.name] AS k, count(*) AS c \
         GROUP BY size([(g:Genre)-[:IN_GENRE]-(n1) | 1])",
    );
    assert!(
        err.contains("AmbiguousAggregationExpression")
            && err.contains("non-grouping sub-expression `n1`"),
        "expected the n1 implicit-grouping rejection, got {err}"
    );
}

/// Controls: the rejection is the complex-key shape, not the
/// comprehension itself. A property key restated through `size()`, the
/// comprehension as an exact non-aggregating item beside a plain
/// aggregate, a comprehension whose joined variable IS the key, and the
/// user-written `COLLECT { … }` spelling of the same complex key (whose
/// body shadows the outer name under explicit `GROUP BY`, so it reads
/// nothing of the row) all stay accepted.
#[test]
fn the_comprehension_controls_stay_accepted() {
    for src in [
        "MATCH (n1:Genre) \
         RETURN n1.name AS c0, (count(*) - 2) * (size(n1.name) - 1) AS c2 \
         GROUP BY n1.name",
        "MATCH (n1:Genre) \
         RETURN size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) AS c0, count(*) AS c2 \
         GROUP BY size([(g:Genre)-[:IN_GENRE]-(n1) | 1])",
        "MATCH (n1:Genre) \
         RETURN (count(*) - 2) * (size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) - 1) AS c2 \
         GROUP BY n1",
        "MATCH (n1:Genre) \
         RETURN size([(g:Genre)-[:IN_GENRE]-(n1) | 1]) AS c0, count(*) AS c2 \
         GROUP BY n1",
        "MATCH (n1:Genre) \
         RETURN (count(*) - 2) \
                * (size(COLLECT { MATCH (g:Genre)-[:IN_GENRE]-(n1) RETURN 1 }) - 1) AS c2 \
         GROUP BY size(COLLECT { MATCH (g:Genre)-[:IN_GENRE]-(n1) RETURN 1 })",
    ] {
        plan_of(src);
    }
}
