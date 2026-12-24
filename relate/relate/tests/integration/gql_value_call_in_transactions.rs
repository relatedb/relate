//! The GQL `VALUE` × `CALL { … } IN TRANSACTIONS` composition
//! (ADR-1042): the definitions evaluate once at block entry, ahead of
//! the batched call, and the body's entity mutations are visible
//! afterward through `labels()` and label predicates — across `NEXT`,
//! `WHEN` and a braced `UNION` arm, with `ON ERROR CONTINUE REPORT
//! STATUS`, and with a definition inside the body observing earlier
//! batches' committed writes — while the deprecated importing-`WITH`
//! batched call stays refused beside a definition. Split from
//! `gql_value.rs` (the gate and the definition rules), whose gated
//! connection this module shares.

use super::gql_value::gated;
use crate::common;

use common::rows::{err_text, rows, run};
use common::values::{int, list, string};
use relate::Value;

/// Rule 7: the composition matrix above, end to end — a non-projecting
/// body's empty pass-through beside its writes, a projecting body's
/// exports beside the constant, the once-at-entry evaluation, a
/// definition-bound entity read live after the batch, and the one
/// refused shape.
#[test]
fn call_in_transactions_boundaries() {
    let mut c = gated();
    assert!(rows(
        &mut c,
        "VALUE x = 1 CALL (x) { CREATE (:N {v: x}) } IN TRANSACTIONS"
    )
    .is_empty());
    assert_eq!(
        rows(&mut c, "MATCH (n:N) RETURN labels(n) AS l, n.v AS v"),
        vec![vec![list(vec![string("N")]), int(1)]]
    );

    for batched in [
        "VALUE x = 1 CALL (x) { RETURN x AS y } IN TRANSACTIONS RETURN x + y AS r",
        "VALUE x = 1 CALL (x) { RETURN x AS y } IN TRANSACTIONS OF 1 ROWS RETURN x + y AS r",
    ] {
        assert_eq!(rows(&mut c, batched), vec![vec![int(2)]], "{batched}");
    }

    run(&mut c, "CREATE (:A), (:A)");
    assert_eq!(
        rows(
            &mut c,
            "VALUE x = EXISTS { (:Root)-[:R]->() } MATCH (a:A) \
             CALL (a) { CREATE (:Root)-[:R]->(:B) } IN TRANSACTIONS OF 1 ROWS \
             RETURN x"
        ),
        vec![vec![Value::Bool(false)], vec![Value::Bool(false)]]
    );

    run(&mut c, "CREATE (:E {id: 1})");
    assert_eq!(
        rows(
            &mut c,
            "VALUE a = COLLECT { MATCH (x:E {id: 1}) RETURN x }[0] \
             CALL (a) { SET a:Marked } IN TRANSACTIONS \
             RETURN 'Marked' IN labels(a) AS marked, a:Marked AS is_marked, a.id AS id"
        ),
        vec![vec![Value::Bool(true), Value::Bool(true), int(1)]]
    );

    run(
        &mut c,
        "VALUE x = 1 RETURN x AS a NEXT CALL (a) { CREATE (:N2 {v: a}) } IN TRANSACTIONS",
    );
    assert_eq!(
        rows(&mut c, "MATCH (n:N2) RETURN n.v AS v"),
        vec![vec![int(1)]]
    );

    run(
        &mut c,
        "VALUE x = 1 WHEN true THEN { CALL (x) { CREATE (:N3 {v: x}) } IN TRANSACTIONS }",
    );
    assert_eq!(
        rows(&mut c, "MATCH (n:N3) RETURN n.v AS v"),
        vec![vec![int(1)]]
    );

    run(
        &mut c,
        "WHEN true THEN { VALUE x = 1 CALL (x) { CREATE (:N4 {v: x}) } IN TRANSACTIONS }",
    );
    assert_eq!(
        rows(&mut c, "MATCH (n:N4) RETURN n.v AS v"),
        vec![vec![int(1)]]
    );

    assert_eq!(
        rows(
            &mut c,
            "{ VALUE x = 1 CALL (x) { CREATE (:N5 {v: x}) } IN TRANSACTIONS RETURN x AS u } \
             UNION { RETURN 7 AS u }"
        ),
        vec![vec![int(1)], vec![int(7)]]
    );

    assert_eq!(
        rows(
            &mut c,
            "VALUE two = 2 UNWIND [0, 1] AS i \
             CALL (i, two) { CREATE (:X {e: two / i}) } IN TRANSACTIONS OF 1 ROWS \
             ON ERROR CONTINUE REPORT STATUS AS s \
             RETURN i, s.committed AS committed"
        ),
        vec![
            vec![int(0), Value::Bool(false)],
            vec![int(1), Value::Bool(true)]
        ]
    );

    assert_eq!(
        rows(
            &mut c,
            "UNWIND [1, 2] AS r \
             CALL (r) { VALUE seen = COUNT { MATCH (w:W) } CREATE (:W) RETURN seen AS s } \
             IN TRANSACTIONS OF 1 ROWS \
             RETURN r, s"
        ),
        vec![vec![int(1), int(0)], vec![int(2), int(1)]]
    );

    let rejected =
        c.query("VALUE x = 1 CALL { WITH x RETURN x + 1 AS y } IN TRANSACTIONS RETURN y");
    let error = err_text(rejected);
    assert!(
        error.contains("InvalidClauseComposition"),
        "expected InvalidClauseComposition for the importing-WITH batched call, got: {error}"
    );
}
