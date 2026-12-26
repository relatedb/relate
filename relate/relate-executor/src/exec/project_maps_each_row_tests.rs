//! [`super::maps_each_row`]'s and [`super::streams_terminal`]'s shape tables,
//! a child of `stream_terminal.rs`.

use super::*;
use crate::exec::test_support::clauses_of;

/// Whether the first projection (`WITH`/`RETURN`) of `cypher` only maps rows.
fn maps(cypher: &str) -> bool {
    let clauses = clauses_of(cypher);
    let fields = clauses
        .iter()
        .find_map(ProjectionFields::from_clause)
        .expect("a projection");
    maps_each_row(&fields)
}

/// The predicate pins each breaker: every one keeps the held path, and
/// the plain map (with a per-row `WHERE`) streams.
#[test]
fn only_a_pure_map_streams() {
    assert!(maps("MATCH (n) WITH n.x AS x WHERE x > 1 RETURN x"));
    assert!(maps("MATCH (n) RETURN n.x AS x"));
    for breaker in [
        "MATCH (n) RETURN DISTINCT n.x AS x",
        "MATCH (n) RETURN count(n) AS c",
        "MATCH (n) RETURN n.x AS x ORDER BY x",
        "MATCH (n) RETURN n.x AS x SKIP 1",
        "MATCH (n) RETURN n.x AS x LIMIT 1",
        "MATCH (n) WITH n.x AS x WHERE count(x) > 1 RETURN x",
    ] {
        assert!(!maps(breaker), "{breaker}");
    }
}

/// Whether the first projection of `cypher` streams as a terminal `RETURN`.
fn streams(cypher: &str) -> bool {
    let clauses = clauses_of(cypher);
    let fields = clauses
        .iter()
        .find_map(ProjectionFields::from_clause)
        .expect("a projection");
    streams_terminal(&fields)
}

/// A row-invariant `SKIP`/`LIMIT` streams as a window over the batches
/// (ADR-1047); a bound that differs per evaluation and every breaker keep
/// the materialized terminal, and `maps_each_row` (the `WITH` rule) still
/// refuses a page.
#[test]
fn a_row_invariant_page_streams_and_a_breaker_does_not() {
    for paged in [
        "MATCH (n) RETURN n.x AS x LIMIT 5",
        "MATCH (n) RETURN n.x AS x SKIP 5",
        "MATCH (n) RETURN n.x AS x SKIP 5 LIMIT $n",
        "MATCH (n) RETURN n.x AS x SKIP 1 + 1 LIMIT 2 * 3",
    ] {
        assert!(streams(paged), "{paged}");
        assert!(!maps(paged), "{paged}");
    }
    for kept in [
        "MATCH (n) RETURN n.x AS x LIMIT toInteger(rand() * 10)",
        "MATCH (n) RETURN n.x AS x SKIP toInteger(rand() * 10) LIMIT 5",
        "MATCH (n) RETURN DISTINCT n.x AS x LIMIT 5",
        "MATCH (n) RETURN n.x AS x ORDER BY x LIMIT 5",
        "MATCH (n) RETURN count(n) AS c LIMIT 5",
    ] {
        assert!(!streams(kept), "{kept}");
    }
}
