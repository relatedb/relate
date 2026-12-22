//! A mixed aggregation expression may read a grouping key through a
//! scalar function call: `WITH count(n) AS c MATCH (m) RETURN
//! toFloat(c) / count(m) AS coverage, c` (REL8-1869) — the later
//! aggregation's implicit grouping key `c` is a plain variable in the
//! current scope whatever aggregating WITH produced it, and is
//! referenceable through `toFloat` exactly like a property of a key
//! variable. The executed answers over a three-node fixture are pinned
//! here (the live-verified Neo4j 2026.10.1 behavior), beside the bisect
//! controls: the bare-alias base, the plain-variable twin that disproves
//! any provenance leak, and the rejections the relaxation must not
//! cross.

use crate::common;

use relate::Value;

use common::fixtures::connection;
use common::rows::assert_ambiguous_aggregation;

/// The file's one fixture: two `:N` nodes carrying `p1` and one `:M` node.
fn seeded() -> relate::Connection {
    let mut c = connection();
    c.query("CREATE (:N {p1: 1}), (:N {p1: 2}), (:M)").unwrap();
    c
}

/// Decode a (coverage, key) row set into native pairs sorted by coverage:
/// the control queries assert exact row sets, and the engine's row order
/// is group-insertion order.
fn sorted_coverage_rows(result: relate::QueryResult) -> Vec<(f64, i64)> {
    let mut rows: Vec<(f64, i64)> = result
        .rows
        .into_iter()
        .map(|row| match row.as_slice() {
            [Value::Float(x), Value::Int(y)] => (*x, *y),
            other => panic!("expected (float, int) coverage rows, got {other:?}"),
        })
        .collect();
    rows.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    rows
}

// The issue's exact query, executed and not just planned: the fixture is
// two :N nodes carrying p1 and one :M node — `MATCH (n) WHERE n.p1 IS
// NOT NULL` finds the two :N, the WITH collapses them to one row c = 2,
// the unlabeled `MATCH (m)` matches ALL THREE nodes (the :M included),
// and the RETURN groups by c and counts m per group: coverage =
// toFloat(2) / 3 = 0.6666666666666666, one row.
#[test]
fn aggregation_alias_reused_as_grouping_key_through_a_scalar_call() {
    let mut c = seeded();

    // Planning is accepted: the plan nests the two aggregations with the
    // carried c as the second one's key.
    let q = "MATCH (n) WHERE n.p1 IS NOT NULL WITH count(n) AS c MATCH (m) \
             RETURN toFloat(c) / count(m) AS coverage, c";
    c.query(&format!("EXPLAIN {q}")).unwrap();

    let r = c.query(q).unwrap();
    assert_eq!(
        r.rows,
        vec![vec![Value::Float(2.0 / 3.0), Value::Int(2)]],
        "rows: {:?}",
        r.rows
    );
}

// The bisect controls around the issue's shape: the alias reused bare
// beside an aggregation (the base that always worked), the
// plain-variable twin (the key's provenance is irrelevant — a
// non-aggregating WITH's alias reads identically through a call), and
// the single-clause form over the projected key expression itself.
#[test]
fn scalar_call_mixed_aggregation_controls() {
    let mut c = seeded();

    // Bare beside the aggregation: one row — c = 2, count(m) = 3 over
    // the unlabeled (m).
    let r = c
        .query(
            "MATCH (n) WHERE n.p1 IS NOT NULL WITH count(n) AS c MATCH (m) \
             RETURN c, count(m)",
        )
        .unwrap();
    assert_eq!(r.rows, vec![vec![Value::Int(2), Value::Int(3)]]);

    // The plain-variable twin: two groups (p = 1, 2), count(m) = 3 each.
    let r = c
        .query(
            "MATCH (n) WHERE n.p1 IS NOT NULL WITH n.p1 AS p MATCH (m) \
             RETURN toFloat(p) / count(m) AS coverage, p",
        )
        .unwrap();
    assert_eq!(sorted_coverage_rows(r), [(1.0 / 3.0, 1), (2.0 / 3.0, 2)]);

    // The single-clause form: the key is the projected n.p1 itself, so
    // each group counts one n.
    let r = c
        .query(
            "MATCH (n) WHERE n.p1 IS NOT NULL \
             RETURN toFloat(n.p1) / count(n) AS coverage, n.p1",
        )
        .unwrap();
    assert_eq!(sorted_coverage_rows(r), [(1.0, 1), (2.0, 2)]);
}

// The relaxation extends exactly the existing grouping coverage, no
// further: a scalar call over a variable the clause does not group by
// stays the ambiguous shape.
#[test]
fn scalar_call_over_a_non_grouped_variable_stays_ambiguous() {
    let mut c = seeded();

    assert_ambiguous_aggregation(
        &mut c,
        "MATCH (n) WITH n.p1 AS p, n.p2 AS q MATCH (m) RETURN toFloat(q) / count(m) AS x, p",
    );
}

// The star coverage below reaches a single-hop property of a variable `*`
// carries, and nothing else (live Neo4j 2026.09 refuses the first two too).
#[test]
fn star_property_coverage_stops_at_the_carried_variable() {
    let mut c = seeded();

    for q in [
        // `k` is not carried by `*`: implicit grouping.
        "MATCH (m), (k) RETURN m, toFloat(k.p1) + count(*) AS x",
        // `*` beside an explicit GROUP BY key list stays refused.
        "MATCH (m) RETURN *, m.p1 + count(*) AS x GROUP BY m.p1",
        // A chained property is no simple grouping leaf, star or not.
        "MATCH (m) RETURN *, m.a.b + count(*) AS x",
    ] {
        assert_ambiguous_aggregation(&mut c, q);
    }
}

// REL8-1939: `*` carries every in-scope variable as a grouping key
// (ADR-0198 ruling 1), so one group is one carried row and a property of
// that variable is the group's own value, read through a scalar call, an
// operator, an aggregate argument or ORDER BY. Live Neo4j 2026.09
// returns the same rows for each statement below (x = 2.0, 3.0, null).
#[test]
fn star_carried_property_leaf_reads_as_the_groups_own_value() {
    let mut c = seeded();

    let r = c
        .query("MATCH (m) RETURN *, toFloat(m.p1) + count(*) AS x ORDER BY x")
        .unwrap();
    let x: Vec<Value> = r.rows.iter().map(|row| row[1].clone()).collect();
    assert_eq!(
        x,
        [Value::Float(2.0), Value::Float(3.0), Value::Null],
        "rows: {:?}",
        r.rows
    );

    for q in [
        "MATCH (m) RETURN *, m.p1 + count(*) AS x",
        "MATCH (m) WITH *, m.p1 + count(*) AS x RETURN x",
        "MATCH (m) RETURN *, m.p1 + count(m.p1) AS x",
        "MATCH (m) RETURN *, collect(m.p1) + [m.p1] AS x",
        "MATCH (m) RETURN *, sum(m.p1) AS s",
        "MATCH (m) RETURN *, count(*) AS c ORDER BY m.p1",
        "MATCH (m) RETURN *, count(*) AS c ORDER BY toFloat(m.p1) + count(*)",
        "MATCH (m) RETURN *, count(*) AS c ORDER BY m.p1 + c",
    ] {
        let r = c.query(q).unwrap();
        // One group per carried row.
        assert_eq!(r.rows.len(), 3, "{q}: {:?}", r.rows);
    }
}

// A non-deterministic call over the key rides the same admission as a
// deterministic one (live Neo4j 2026.10.1 admits `coalesce(rand(), c) /
// count(m)`). The grouping differs: Neo4j groups by the per-row
// remainder — one group per row, count(m) = 1 each — while Relate's
// implicit group key stays the projected items, so the call takes one
// value per group: a single row, keyed c = 2, coverage a float below
// 1/3 (rand() in [0, 1) over the three m matches).
#[test]
fn non_deterministic_call_over_the_key_takes_one_value_per_group() {
    let mut c = seeded();

    let r = c
        .query(
            "MATCH (n) WHERE n.p1 IS NOT NULL WITH count(n) AS c MATCH (m) \
             RETURN coalesce(rand(), c) / count(m) AS coverage, c",
        )
        .unwrap();
    let rows = sorted_coverage_rows(r);
    assert_eq!(rows.len(), 1, "rows: {rows:?}");
    let (coverage, key) = rows[0];
    assert_eq!(key, 2);
    assert!(
        (0.0..1.0 / 3.0).contains(&coverage),
        "coverage must be a rand-derived float, got {coverage}"
    );
}
