//! The F271 order-key error semantics: a `RETURN`'s `ORDER BY` key over a
//! non-projected variable is evaluated for every row, so its evaluation
//! error fails the statement, while the deprecated resolution's bound keys
//! still order the rows.

use super::test_support::{exec_cypher, try_exec_cypher};

use crate::graph::Graph;
use relate_core::Value;

/// The F271 shapes' fixture: three `:City` nodes in creation order
/// `c3, c1, c2` with `area` 300, 100, 200 — so a key over `n.area` orders
/// the names opposite to their emission order and the error shapes fail on
/// more than one row position (the first, a later one, all).
fn city_graph() -> Graph {
    let builder = super::test_support::Builder::new();
    for (name, area) in [("c3", 300.0), ("c1", 100.0), ("c2", 200.0)] {
        builder.prop_node(
            name,
            &["City"],
            &[
                ("name", Value::String(name.into())),
                ("area", Value::Float(area)),
            ],
        );
    }
    builder.done()
}

/// F271: a `RETURN`'s `ORDER BY` key over a non-projected variable is
/// evaluated for every row, so its evaluation error fails the statement —
/// the same answer the projected-alias, `WITH`-form and constant-key
/// controls already give — instead of sorting the row under a null key.
/// The perturbations stay on the one parked-key plan: `DESC`, the mirrored
/// operand order, the `SKIP`/`LIMIT` window, a `CASE` that fails only on
/// a later row, and the invalid-point argument rejection.
#[test]
fn an_order_by_key_error_over_a_non_projected_variable_fails_the_statement() {
    for cypher in [
        "MATCH (n:City) RETURN n.name AS c ORDER BY 1/0 + n.area",
        "MATCH (n:City) RETURN n.name AS c ORDER BY n.area + 1/0",
        "MATCH (n:City) RETURN n.name AS c ORDER BY 1/0 + n.area DESC",
        "MATCH (n:City) RETURN n.name AS c ORDER BY 1/0 + n.area LIMIT 1",
        "MATCH (n:City) RETURN n.name AS c ORDER BY 1/0 + n.area SKIP 1 LIMIT 1",
        "MATCH (n:City) RETURN n.name AS c ORDER BY CASE WHEN n.area > 150 THEN 1/0 ELSE n.area END",
        "MATCH (n:City) RETURN n.name AS c ORDER BY CASE WHEN n.area = 100 THEN 1/0 ELSE n.area END",
        "MATCH (n:City) WITH n.name AS c ORDER BY 1/0 + n.area RETURN c",
        "MATCH (n:City) RETURN n.name AS c, n.area AS a ORDER BY 1/0 + a",
        "MATCH (n:City) WITH n ORDER BY 1/0 + n.area RETURN n.name AS c",
        "MATCH (n:City) RETURN n.name AS c ORDER BY 1/0",
    ] {
        let err = match try_exec_cypher(&city_graph(), cypher) {
            Ok(_) => panic!("{cypher}: expected the key's error to fail the statement"),
            Err(e) => e,
        };
        assert!(
            matches!(err, relate_core::Error::Arithmetic(_)),
            "{cypher}: {err:?}"
        );
    }
    let err = match try_exec_cypher(
        &city_graph(),
        "MATCH (n2:City) RETURN 1 AS c ORDER BY point({x: n2.area, y: n2.area, srid: 4326}).srid",
    ) {
        Ok(_) => panic!("expected the invalid point to fail the statement"),
        Err(e) => e,
    };
    assert!(
        matches!(err, relate_core::Error::ArgumentValue { .. }),
        "{err:?}"
    );
}

/// The deprecated resolution itself stays: a key reading a non-projected
/// variable the row still binds evaluates against it and orders the rows —
/// `c1, c2, c3` by `area` — never a null key, on the full sort and the
/// `LIMIT` window alike.
#[test]
fn an_order_by_key_over_a_bound_non_projected_variable_still_sorts() {
    let ascending = |cypher: &str| {
        let r = exec_cypher(&city_graph(), cypher);
        assert_eq!(r.columns, vec!["c".to_string()], "{cypher}");
        r.rows
    };
    let names = |rows: Vec<Vec<Value>>| {
        rows.into_iter()
            .map(|row| row[0].clone())
            .collect::<Vec<_>>()
    };
    let by_area = names(ascending(
        "MATCH (n:City) RETURN n.name AS c ORDER BY n.area",
    ));
    assert_eq!(
        by_area,
        vec![
            Value::String("c1".into()),
            Value::String("c2".into()),
            Value::String("c3".into())
        ]
    );
    let by_area_desc = names(ascending(
        "MATCH (n:City) RETURN n.name AS c ORDER BY n.area DESC",
    ));
    assert_eq!(
        by_area_desc,
        vec![
            Value::String("c3".into()),
            Value::String("c2".into()),
            Value::String("c1".into())
        ]
    );
    let top = names(ascending(
        "MATCH (n:City) RETURN n.name AS c ORDER BY n.area LIMIT 2",
    ));
    assert_eq!(
        top,
        vec![Value::String("c1".into()), Value::String("c2".into())]
    );
}
