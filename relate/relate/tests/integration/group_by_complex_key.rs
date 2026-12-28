//! REL8-4015: under an explicit `GROUP BY`, a complex grouping key
//! restated inside an aggregating item is rejected — only a variable, a
//! property access, or a static map access on a variable is a
//! recognizable grouping key inside an aggregating expression, because
//! a pattern comprehension joins the outer variable its pattern names
//! (ADR-0685) and that joined read is what the key must cover. The
//! controls pin the accepted shapes beside it.

use crate::common;

use relate::Value;

use common::fixtures::connection;
use common::rows::{assert_rejected, rows_by_column};

fn genre_store() -> relate::Connection {
    let mut c = connection();
    c.query(
        "CREATE (scifi:Genre {name: 'scifi'}), (docu:Genre {name: 'docu'}), \
         (m1:Movie {title: 'm1'}), (m2:Movie {title: 'm2'}), (m3:Movie {title: 'm3'}), \
         (m1)-[:IN_GENRE]->(scifi), (m2)-[:IN_GENRE]->(scifi), (m3)-[:IN_GENRE]->(docu)",
    )
    .unwrap();
    c
}

/// The ticket repro: the pattern-comprehension key repeated inside the
/// aggregating item is an implicit grouping expression — the
/// comprehension joins `n1`, and no complex key covers that join. The
/// rejection fires at compile time, so the store's contents do not
/// matter.
#[test]
fn a_repeated_comprehension_key_inside_an_aggregating_item_is_rejected() {
    let mut c = genre_store();
    let error = assert_rejected(
        &mut c,
        "MATCH (n1:Genre) \
         RETURN size([(g:Movie)-[:IN_GENRE]->(n1) | 1]) AS c0, \
                (count(*) - 2) * (size([(g:Movie)-[:IN_GENRE]->(n1) | 1]) - 1) AS c2 \
         GROUP BY size([(g:Movie)-[:IN_GENRE]->(n1) | 1])",
        "AmbiguousAggregationExpression",
    );
    let rendered = error.to_string();
    assert!(
        rendered.contains("non-grouping sub-expression `n1`"),
        "expected the joined anchor named, got: {rendered}"
    );
}

/// The property-key control: restating a property grouping key inside
/// the aggregating item through `size()` stays accepted and answers —
/// the leaf is the recognizable key `n1.name` itself.
#[test]
fn a_property_key_repeated_inside_an_aggregating_item_answers() {
    let mut c = genre_store();
    let r = c
        .query(
            "MATCH (n1:Genre) \
             RETURN n1.name AS c0, (count(*) - 2) * (size(n1.name) - 1) AS c2 \
             GROUP BY n1.name ORDER BY c0",
        )
        .unwrap();
    assert_eq!(
        r.rows,
        vec![
            vec![Value::String("docu".into()), Value::Int(-3)],
            vec![Value::String("scifi".into()), Value::Int(-4)],
        ]
    );
}

/// The exact-key control: the comprehension as a whole non-aggregating
/// item beside a plain aggregate stays accepted. The comprehension
/// evaluates as the key (its per-row correlation under explicit keys is
/// REL8-4009's own track), so only the row shape is pinned here.
#[test]
fn a_comprehension_key_as_an_exact_item_beside_an_aggregate_answers() {
    let mut c = genre_store();
    let r = c
        .query(
            "MATCH (n1:Genre) \
             RETURN size([(g:Movie)-[:IN_GENRE]->(n1) | 1]) AS c0, count(*) AS c2 \
             GROUP BY size([(g:Movie)-[:IN_GENRE]->(n1) | 1]) ORDER BY c0",
        )
        .unwrap();
    assert_eq!(
        r.rows,
        vec![
            vec![Value::Int(1), Value::Int(1)],
            vec![Value::Int(2), Value::Int(1)],
        ]
    );
}

/// A comprehension whose joined variable is itself the grouping key
/// stays accepted and answers per group — the join reads a value the
/// key fixes.
#[test]
fn a_comprehension_reading_the_grouping_variable_answers_per_group() {
    let mut c = genre_store();
    let r = c
        .query(
            "MATCH (n1:Genre) \
             RETURN n1.name AS name, count(*) AS c, \
                    size([(g:Movie)-[:IN_GENRE]->(n1) | 1]) AS ms \
             GROUP BY n1 ORDER BY name",
        )
        .unwrap();
    let by_name = rows_by_column(&r);
    assert_eq!(by_name.len(), 2);
    assert_eq!(by_name[0]["name"], Value::String("docu".into()));
    assert_eq!(by_name[0]["c"], Value::Int(1));
    assert_eq!(by_name[0]["ms"], Value::Int(1));
    assert_eq!(by_name[1]["name"], Value::String("scifi".into()));
    assert_eq!(by_name[1]["c"], Value::Int(1));
    assert_eq!(by_name[1]["ms"], Value::Int(2));
}
