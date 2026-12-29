//! GitHub #2220: `ORDER BY r.ts DESC, id(r) DESC` over a single typed hop is
//! the typed chunk's stored order (ADR-0035, ADR-0203), so its `SKIP`/`LIMIT`
//! page stops the walk exactly as the ts-only shape does — one page of
//! neighbor walks, not the whole adjacency.
//!
//! This pins the plan shape at the PROFILE boundary: the explicit `id(r) DESC`
//! tie lands on the same `Expand` operator and strategy as the ts-only shape
//! (it does not silently decline to a full walk), its page equals the ts-only
//! page, `$param` bounds stop the same way, and an `id(r) ASC` tie or a
//! computed first key keeps the same operator while walking every relationship.

#![forbid(unsafe_code)]

use crate::common;

use common::plan::{find_node, plan, strategy_of, tree_metric};
use common::rows::{rows, run, run_with_params};
use common::values::params;

use relate::Value;

/// A hub `(a:A)` with `N` `:R` outgoing relationships whose `ts` repeats every
/// `STEPS` rows, so the id tie-break decides every page inside a timestamp.
const N: i64 = 2_048;
const STEPS: i64 = 8;

fn seeded() -> relate::Connection {
    let mut c = common::fixtures::connection();
    run(
        &mut c,
        &format!(
            "CREATE (a:A {{x: 0}}) WITH a UNWIND range(1, {N}) AS i \
             CREATE (a)-[:R {{ts: toInteger((i - 1) / {STEPS})}}]->(:B {{x: i}})"
        ),
    );
    c
}

/// The neighbour walks a PROFILEd statement reports across its whole plan.
fn walks(c: &mut relate::Connection, query: &str) -> u64 {
    let result = run(c, &format!("PROFILE {query}"));
    tree_metric(plan(&result), |m| m.reads.neighbor_walks)
}

/// The `Expand` operator's `(name, strategy)` — the plan-shape pair every
/// ordered-walk spelling must share (and prove it did not decline).
fn expand_shape(c: &mut relate::Connection, query: &str) -> (String, Option<String>) {
    let result = run(c, &format!("PROFILE {query}"));
    let node = find_node(plan(&result), "Expand").expect("the expansion");
    (node.operator.clone(), strategy_of(node).map(str::to_string))
}

const TS_ONLY: &str = "MATCH (a:A)-[r:R]->(b) RETURN r.ts AS ts, id(r) AS rid, b.x AS x \
                       ORDER BY r.ts DESC SKIP 1 LIMIT 2";
const ID_TIE: &str = "MATCH (a:A)-[r:R]->(b) RETURN r.ts AS ts, id(r) AS rid, b.x AS x \
                      ORDER BY r.ts DESC, id(r) DESC SKIP 1 LIMIT 2";

#[test]
fn id_desc_tie_stops_the_walk_on_the_ts_only_operator() {
    let mut c = seeded();

    // Both shapes walk exactly the page — the explicit tie adds no work.
    assert_eq!(
        walks(&mut c, TS_ONLY),
        3,
        "ts-only walks the page: {TS_ONLY}"
    );
    assert_eq!(
        walks(&mut c, ID_TIE),
        3,
        "id(r) DESC tie walks the page: {ID_TIE}"
    );

    // The tie lands on the same operator and strategy as the ts-only shape.
    assert_eq!(
        expand_shape(&mut c, ID_TIE),
        expand_shape(&mut c, TS_ONLY),
        "the id(r) DESC tie keeps the ts-only operator"
    );

    // The stored order is total, so the explicit tie's page equals ts-only's.
    assert_eq!(rows(&mut c, ID_TIE), rows(&mut c, TS_ONLY));
}

#[test]
fn id_desc_tie_with_param_bounds_stops() {
    let mut c = seeded();
    let paged = "MATCH (a:A)-[r:R]->(b) RETURN r.ts AS ts, id(r) AS rid \
                 ORDER BY r.ts DESC, id(r) DESC SKIP $s LIMIT $n";
    let result = run_with_params(
        &mut c,
        &format!("PROFILE {paged}"),
        params(&[("s", Value::Int(1)), ("n", Value::Int(2))]),
    );
    let tree = plan(&result);
    assert_eq!(
        tree_metric(tree, |m| m.reads.neighbor_walks),
        3,
        "$param bounds walk the page"
    );
    assert!(
        find_node(tree, "Expand").is_some(),
        "the parameterized shape keeps the Expand operator"
    );
    // The parameterized page answers the literal page (same two columns).
    let bound = run_with_params(
        &mut c,
        paged,
        params(&[("s", Value::Int(1)), ("n", Value::Int(2))]),
    );
    assert_eq!(
        bound.rows,
        rows(
            &mut c,
            "MATCH (a:A)-[r:R]->(b) RETURN r.ts AS ts, id(r) AS rid \
             ORDER BY r.ts DESC, id(r) DESC SKIP 1 LIMIT 2",
        ),
        "$param bounds answer the literal page"
    );
}

/// An `id(r) ASC` tie and a computed first key name orders the chunk does not
/// store, so both keep the `Expand` operator and walk every relationship — yet
/// each page still equals the full sort's slice.
#[test]
fn id_asc_and_computed_key_keep_the_full_walk() {
    let mut c = seeded();

    for (full, paged) in [
        (
            "MATCH (a:A)-[r:R]->(b) RETURN r.ts AS ts, id(r) AS rid \
             ORDER BY r.ts DESC, id(r) ASC",
            "MATCH (a:A)-[r:R]->(b) RETURN r.ts AS ts, id(r) AS rid \
             ORDER BY r.ts DESC, id(r) ASC SKIP 1 LIMIT 2",
        ),
        (
            "MATCH (a:A)-[r:R]->(b) RETURN r.ts AS ts, id(r) AS rid \
             ORDER BY r.ts + 0 DESC, id(r) DESC",
            "MATCH (a:A)-[r:R]->(b) RETURN r.ts AS ts, id(r) AS rid \
             ORDER BY r.ts + 0 DESC, id(r) DESC SKIP 1 LIMIT 2",
        ),
    ] {
        // The declined shape keeps the Expand operator and walks every rel.
        assert!(
            expand_shape(&mut c, paged).0 == "Expand",
            "the declined shape still runs the Expand operator: {paged}"
        );
        assert_eq!(
            walks(&mut c, paged),
            N as u64,
            "a non-stored order keeps the full walk: {paged}"
        );
        let full_rows = rows(&mut c, full);
        assert_eq!(rows(&mut c, paged), full_rows[1..3], "{paged}");
    }
}
