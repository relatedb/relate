use std::sync::Arc;

use relate::{Connection, Value};

use crate::common;

const ID_PREFIX: &str = "Item:";
const SEEDED_NODES: usize = 2_000;

fn make_ids(count: usize, width: usize) -> Value {
    let pad = width
        .checked_sub(ID_PREFIX.len())
        .expect("id width must fit ID_PREFIX");
    let items: Vec<Value> = (0..count)
        .map(|i| Value::String(Arc::from(format!("{ID_PREFIX}{i:0pad$}"))))
        .collect();
    common::list(items)
}

fn seeded_connection() -> Connection {
    let mut conn = common::unique_constrained("item_id", "Item", "_id");
    let params = common::params(&[
        ("short", make_ids(SEEDED_NODES, 12)),
        ("wide", make_ids(SEEDED_NODES, 20)),
    ]);
    common::run_with_params(
        &mut conn,
        "UNWIND range(0, size($short) - 1) AS i \
         CREATE (:Item {_id: $short[i], uid: $short[i], wide: $wide[i]})",
        params,
    );
    conn
}

#[test]
fn large_in_list_past_former_length_cap_matches_constrained_and_unconstrained() {
    let mut conn = seeded_connection();
    let params = common::params(&[("ids", make_ids(70_000, 12))]);
    let all = SEEDED_NODES as i64;
    let cases = [
        (
            "MATCH (n:Item) WHERE n._id IN $ids RETURN count(n) AS c",
            all,
        ),
        (
            "MATCH (n:Item) WHERE n.uid IN $ids RETURN count(n) AS c",
            all,
        ),
        (
            "MATCH (n:Item WHERE n._id IN $ids) RETURN count(n) AS c",
            all,
        ),
        (
            "MATCH (n:Item) WHERE NOT (n._id IN $ids) RETURN count(n) AS c",
            0,
        ),
        (
            "MATCH (n:Item) WHERE n._id IN $ids OR n.uid = 'missing' RETURN count(n) AS c",
            all,
        ),
    ];

    for (query, want) in cases {
        let res = common::run_with_params(&mut conn, query, params.clone());
        assert_eq!(res.rows, vec![vec![Value::Int(want)]], "query: {query}");
    }
}

#[test]
fn large_in_list_past_former_string_byte_cap_matches_wide_strings() {
    let mut conn = seeded_connection();
    let params = common::params(&[("ids", make_ids(53_000, 20))]);

    let wide_res = common::run_with_params(
        &mut conn,
        "MATCH (n:Item) WHERE n.wide IN $ids RETURN count(n) AS c",
        params,
    );
    assert_eq!(wide_res.rows, vec![vec![Value::Int(SEEDED_NODES as i64)]]);
}

#[test]
fn large_in_list_perturbations_keep_stable_profile_plan_shape() {
    let mut conn = seeded_connection();
    let expected = vec![vec![Value::Int(SEEDED_NODES as i64)]];

    let profiled_small = common::run_with_params(
        &mut conn,
        "PROFILE MATCH (n:Item) WHERE n._id IN $ids RETURN count(n) AS c",
        common::params(&[("ids", make_ids(SEEDED_NODES, 12))]),
    );

    let large_params = common::params(&[("ids", make_ids(70_000, 12))]);
    let profiled_clause = common::run_with_params(
        &mut conn,
        "PROFILE MATCH (n:Item) WHERE n._id IN $ids RETURN count(n) AS c",
        large_params.clone(),
    );
    assert_eq!(profiled_clause.rows, expected);

    let plan_clause = common::plan::plan(&profiled_clause);
    common::plan::assert_same_shape(plan_clause, common::plan::plan(&profiled_small));

    let profiled_inline = common::run_with_params(
        &mut conn,
        "PROFILE MATCH (n:Item WHERE n._id IN $ids) RETURN count(n) AS c",
        large_params,
    );
    assert_eq!(profiled_inline.rows, expected);
    common::plan::assert_same_shape(plan_clause, common::plan::plan(&profiled_inline));
}

#[test]
fn large_in_list_declines_cleanly_under_tight_workspace_pool() {
    let mut conn = common::workspace_capped(128 << 10);
    common::run(&mut conn, "UNWIND range(0, 19) AS i CREATE (:Item {k: i})");

    let ids: Vec<Value> = (0..20_000_i64).map(Value::Int).collect();
    let params = common::params(&[("ids", common::list(ids))]);

    let res = common::run_with_params(
        &mut conn,
        "MATCH (n:Item) WHERE n.k IN $ids RETURN count(n) AS c",
        params,
    );
    assert_eq!(res.rows, vec![vec![Value::Int(20)]]);
}

#[test]
fn in_list_matches_uncommitted_write_scratch_nodes() {
    let mut conn = common::unique_constrained("item_id", "Item", "_id");
    conn.begin().unwrap();
    common::run_with_params(
        &mut conn,
        "UNWIND $ids AS id CREATE (:Item {_id: id})",
        common::params(&[("ids", make_ids(50, 12))]),
    );

    let res = common::run_with_params(
        &mut conn,
        "MATCH (n:Item) WHERE n._id IN $ids RETURN count(n) AS c",
        common::params(&[("ids", make_ids(100, 12))]),
    );
    assert_eq!(res.rows, vec![vec![Value::Int(50)]]);
    conn.rollback().unwrap();
}
