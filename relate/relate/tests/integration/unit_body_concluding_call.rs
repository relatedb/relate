//! A unit statement body concluding in a procedure call: a `CALL { … }`
//! body or a `WHEN … THEN { … }` / `ELSE { … }` arm whose final stage ends
//! in `CALL p() YIELD x` (a lone call) or a void call (`db.awaitIndexes()`)
//! has no `RETURN`, so it passes each outer row through exactly once —
//! never multiplied by the call's rows, never dropped by a void call's
//! empty result — and a top-level unit `WHEN` returns no rows. A `NEXT`
//! stage ending in a void call seeds the next stage with one row
//! (ADR-0287), like a write stage. A standalone top-level call keeps
//! returning its own rows. Every expectation is the reference
//! implementation's answer on the `CREATE (:A), (:B)` graph, except the
//! one pinned engine answer its test marks.

use crate::common;

use common::{column_ints, column_strings, connection, rows, run};

/// The two-label graph every case runs on: `db.labels()` yields two rows.
fn ab_store() -> relate::Connection {
    let mut c = connection();
    run(&mut c, "CREATE (:A), (:B)");
    c
}

fn sorted_strings(c: &mut relate::Connection, statement: &str) -> Vec<String> {
    let mut strings = column_strings(c, statement);
    strings.sort();
    strings
}

#[test]
fn a_call_body_concluding_in_a_yield_call_passes_each_outer_row_once() {
    let mut c = ab_store();
    for statement in [
        "CALL () { CALL db.labels() YIELD label } RETURN 1 AS z",
        "CALL { CALL db.labels() YIELD label } RETURN 1 AS z",
        "CALL () { RETURN 1 AS a NEXT CALL db.labels() YIELD label } RETURN 1 AS z",
        "OPTIONAL CALL () { CALL db.labels() YIELD label } RETURN 1 AS z",
        "CALL () { CALL () { CALL db.labels() YIELD label } } RETURN 1 AS z",
        "CALL () { CALL db.labels() YIELD label UNION CALL db.labels() YIELD label } \
         RETURN 1 AS z",
    ] {
        assert_eq!(column_ints(&mut c, statement), vec![1], "{statement}");
    }
    assert_eq!(
        column_ints(
            &mut c,
            "UNWIND [1, 2, 3] AS i CALL (i) { CALL db.labels() YIELD label } RETURN i"
        ),
        vec![1, 2, 3]
    );
    assert_eq!(
        rows(
            &mut c,
            "MATCH (n) CALL (n) { CALL db.labels() YIELD label } RETURN n"
        )
        .len(),
        2
    );
}

#[test]
fn a_call_body_concluding_in_a_void_call_keeps_each_outer_row() {
    let mut c = ab_store();
    for statement in [
        "CALL () { CALL db.awaitIndexes() } RETURN 1 AS one",
        "CALL () { MATCH (n) CALL db.awaitIndexes() } RETURN 1 AS one",
        "OPTIONAL CALL () { CALL db.awaitIndexes() } RETURN 1 AS one",
    ] {
        assert_eq!(column_ints(&mut c, statement), vec![1], "{statement}");
    }
    assert_eq!(
        column_ints(
            &mut c,
            "UNWIND [1, 2, 3] AS i CALL (i) { CALL db.awaitIndexes() } RETURN i"
        ),
        vec![1, 2, 3]
    );
    assert_eq!(
        column_ints(
            &mut c,
            "UNWIND [1, 2] AS i CALL (i) { CALL db.awaitIndexes() } IN TRANSACTIONS RETURN i"
        ),
        vec![1, 2]
    );
}

#[test]
fn a_when_arm_concluding_in_a_call_is_unit() {
    let mut c = ab_store();
    for statement in [
        "WHEN true THEN { CALL db.labels() YIELD label }",
        "WHEN true THEN { RETURN 1 AS a NEXT CALL db.labels() YIELD label }",
        "WHEN true THEN { CALL db.awaitIndexes() }",
    ] {
        assert!(rows(&mut c, statement).is_empty(), "{statement}");
    }
    assert_eq!(
        column_ints(
            &mut c,
            "CALL () { WHEN true THEN { CALL db.labels() YIELD label } } RETURN 1 AS z"
        ),
        vec![1]
    );
    assert_eq!(
        column_ints(
            &mut c,
            "UNWIND [1, 2] AS i \
             CALL (i) { WHEN i = 1 THEN { CALL db.labels() YIELD label } } RETURN i"
        ),
        vec![1, 2]
    );
}

#[test]
fn a_void_call_stage_seeds_the_next_stage_with_one_row() {
    let mut c = ab_store();
    for statement in [
        "CALL db.awaitIndexes() NEXT RETURN 1 AS y",
        "UNWIND [1, 2, 3] AS i CALL db.awaitIndexes() NEXT RETURN 1 AS y",
        "MATCH (n:Nope) CALL db.awaitIndexes() NEXT RETURN 1 AS y",
        "UNWIND [1, 2, 3] AS i CREATE (:C) NEXT RETURN 1 AS y",
    ] {
        assert_eq!(column_ints(&mut c, statement), vec![1], "{statement}");
    }
    assert_eq!(
        column_ints(
            &mut c,
            "RETURN 1 AS a NEXT CALL db.awaitIndexes() NEXT RETURN 2 AS b"
        ),
        vec![2]
    );
    // A projecting stage with no rows seeds nothing.
    assert!(rows(&mut c, "MATCH (n:Nope) RETURN n NEXT RETURN 1 AS y").is_empty());
}

#[test]
fn a_yield_call_stage_seeds_the_next_stage_with_its_own_rows() {
    // The engine's answer for a shape the reference rejects at compile
    // time (its body-level call-site rule is separate work), pinned so
    // the seeding rule cannot drift: only a void call seeds one row; a
    // `YIELD` call's rows are the stage's, so an empty one seeds none.
    let statement = "CALL () { CALL db.labels() YIELD label NEXT RETURN count(*) AS c } RETURN c";
    assert_eq!(column_ints(&mut connection(), statement), vec![0]);
    assert_eq!(column_ints(&mut ab_store(), statement), vec![2]);
}

#[test]
fn projecting_bodies_and_standalone_calls_keep_their_rows() {
    let mut c = ab_store();
    assert_eq!(
        sorted_strings(
            &mut c,
            "CALL () { CALL db.labels() YIELD label RETURN label } RETURN label"
        ),
        vec!["A", "B"]
    );
    assert_eq!(
        sorted_strings(
            &mut c,
            "WHEN true THEN { CALL db.labels() YIELD label RETURN label }"
        ),
        vec!["A", "B"]
    );
    assert_eq!(
        sorted_strings(&mut c, "CALL db.labels() YIELD label"),
        vec!["A", "B"]
    );
    assert_eq!(sorted_strings(&mut c, "CALL db.labels()"), vec!["A", "B"]);
    for statement in [
        "CALL db.awaitIndexes()",
        "RETURN 1 AS a NEXT CALL db.awaitIndexes()",
    ] {
        assert!(rows(&mut c, statement).is_empty(), "{statement}");
    }
    assert_eq!(
        column_ints(&mut c, "CALL () { CREATE (:C) } RETURN 1 AS z"),
        vec![1]
    );
}
