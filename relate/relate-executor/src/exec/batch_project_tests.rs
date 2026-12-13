//! Parity and PROFILE plan-shape perturbation tests for zero-hop direct
//! projection ([`super::batch_project`]).

use std::collections::BTreeMap;

use relate_core::Value;

use crate::graph::Graph;
use crate::overlay::ExecGraph;

use super::batch::{take_batch_engagements, with_batch_disabled};
use super::test_support::{
    exec_autocommit, exec_cypher, exec_cypher_on, profiled, try_exec_cypher,
    try_exec_cypher_params, write_scratch, Builder,
};

fn indexed_users() -> Graph {
    let g = Builder::new().done();
    exec_autocommit(&g, "CREATE INDEX user_id FOR (u:User) ON (u.id)").unwrap();
    let mut create = String::from("CREATE ");
    for i in 0..200 {
        if i > 0 {
            create.push_str(", ");
        }
        if i % 2 == 0 {
            create.push_str(&format!(
                "(:User:Active {{id: {i}, name: 'user-{i}', age: {}}})",
                20 + (i % 50)
            ));
        } else {
            create.push_str(&format!("(:User {{id: {i}, name: 'user-{i}'}})"));
        }
    }
    exec_autocommit(&g, &create).unwrap();
    g
}

fn assert_direct_parity(
    g: &Graph,
    cypher: &str,
    params: &BTreeMap<String, Value>,
    engages: bool,
) -> super::QueryResult {
    let _ = take_batch_engagements();
    let direct = try_exec_cypher_params(g, cypher, params).unwrap();
    let count = take_batch_engagements();
    assert_eq!(
        count,
        u32::from(engages),
        "engagement for {cypher}: expected {}, got {count}",
        u32::from(engages)
    );
    let per_row = with_batch_disabled(|| try_exec_cypher_params(g, cypher, params)).unwrap();
    assert_eq!(direct.columns, per_row.columns, "columns for {cypher}");
    assert_eq!(direct.rows, per_row.rows, "rows for {cypher}");
    direct
}

#[test]
fn indexed_point_read_forms_engage_and_match_per_row() {
    let g = indexed_users();
    let hit = BTreeMap::from([("id".to_string(), Value::Int(42))]);
    let miss = BTreeMap::from([("id".to_string(), Value::Int(999_999))]);

    for cypher in [
        "MATCH (u:User {id: $id}) RETURN u.name",
        "MATCH (u:User) WHERE u.id = $id RETURN u.name",
        "MATCH (u:User WHERE u.id = $id) RETURN u.name",
        "MATCH (u:User {id: 42}) RETURN u.name",
    ] {
        let res = assert_direct_parity(&g, cypher, &hit, true);
        assert_eq!(res.rows, vec![vec![Value::String("user-42".into())]]);
    }

    for cypher in [
        "MATCH (u:User {id: $id}) RETURN u.name",
        "MATCH (u:User) WHERE u.id = $id RETURN u.name",
        "MATCH (u:User WHERE u.id = $id) RETURN u.name",
    ] {
        let res = assert_direct_parity(&g, cypher, &miss, true);
        assert!(res.rows.is_empty(), "expected miss for {cypher}");
    }
}

#[test]
fn direct_projection_supports_props_id_element_id_labels_and_consts() {
    let g = indexed_users();
    let params = BTreeMap::from([
        ("id".to_string(), Value::Int(4)),
        ("tag".to_string(), Value::String("vip".into())),
    ]);
    let res = assert_direct_parity(
        &g,
        "MATCH (u:User {id: $id}) RETURN u.name AS name, u.missing AS miss, id(u) AS nid, elementId(u) AS eid, labels(u) AS labs, $tag AS tag, 42 AS num",
        &params,
        true,
    );
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], Value::String("user-4".into()));
    assert_eq!(res.rows[0][1], Value::Null);
    assert_eq!(res.rows[0][5], Value::String("vip".into()));
    assert_eq!(res.rows[0][6], Value::Int(42));
}

#[test]
fn direct_projection_skip_limit_null_props_and_lazy_const_errors() {
    let g = indexed_users();
    let empty = BTreeMap::new();

    // SKIP + LIMIT parity.
    let paged = assert_direct_parity(
        &g,
        "MATCH (u:User) WHERE u.id >= 10 RETURN u.id, u.name SKIP 2 LIMIT 3",
        &empty,
        true,
    );
    assert_eq!(paged.rows.len(), 3);

    // LIMIT 0 short-circuits without scanning.
    let zero = exec_cypher(&g, "MATCH (u:User {id: 1}) RETURN u.name LIMIT 0");
    assert!(zero.rows.is_empty());
    assert_eq!(zero.columns, vec!["u.name"]);

    // Negative SKIP / LIMIT errors match per-row path.
    let err_direct = try_exec_cypher(&g, "MATCH (u:User {id: 1}) RETURN u.name LIMIT -1")
        .err()
        .expect("expected negative LIMIT error")
        .to_string();
    let err_per_row = with_batch_disabled(|| {
        try_exec_cypher(&g, "MATCH (u:User {id: 1}) RETURN u.name LIMIT -1")
    })
    .err()
    .expect("expected negative LIMIT error")
    .to_string();
    assert_eq!(err_direct, err_per_row);

    // Inline `{id: null}` matches nothing (Cypher 3VL).
    let null_prop =
        assert_direct_parity(&g, "MATCH (u:User {id: null}) RETURN u.name", &empty, true);
    assert!(null_prop.rows.is_empty());

    // Zero-row non-evaluation of a failing constant expression.
    let no_err = assert_direct_parity(
        &g,
        "MATCH (u:User {id: 999999}) RETURN 1 / 0 AS boom",
        &empty,
        true,
    );
    assert!(no_err.rows.is_empty());
}

#[test]
fn profile_perturbations_land_on_same_batch_chain_index_seek_plan() {
    let g = indexed_users();
    let q_inline_prop = "MATCH (u:User {id: 42}) RETURN u.name";
    let q_clause_where = "MATCH (u:User) WHERE u.id = 42 RETURN u.name";
    let q_inline_where = "MATCH (u:User WHERE u.id = 42) RETURN u.name";

    let p_prop = profiled(&g, q_inline_prop);
    let p_where = profiled(&g, q_clause_where);
    let p_inline = profiled(&g, q_inline_where);

    fn clause_rec(
        recs: &[crate::metrics::ClauseMetricsRecord],
        idx: usize,
    ) -> &crate::metrics::ClauseMetricsRecord {
        recs.iter()
            .find(|r| r.clause == idx)
            .expect("clause metrics record")
    }

    for (label, recs) in [
        ("inline-prop", &p_prop),
        ("clause-where", &p_where),
        ("inline-where", &p_inline),
    ] {
        let m = clause_rec(recs, 0);
        let r = clause_rec(recs, 1);
        assert!(
            m.batch.ran,
            "{label} should execute on BatchChain (batch.ran=true)"
        );
        assert_eq!(m.rows, Some(1), "{label} MATCH rows");
        assert_eq!(r.rows, Some(1), "{label} RETURN rows");
        assert!(
            m.reads.node_reads <= 2,
            "{label} should use index seek (node_reads={})",
            m.reads.node_reads
        );
    }
    assert_eq!(
        clause_rec(&p_prop, 0).reads.node_reads,
        clause_rec(&p_where, 0).reads.node_reads
    );
    assert_eq!(
        clause_rec(&p_prop, 0).reads.node_reads,
        clause_rec(&p_inline, 0).reads.node_reads
    );
}

#[test]
fn direct_projection_sees_uncommitted_write_overlay() {
    let g = indexed_users();
    let scratch = write_scratch(&g);
    let eg = ExecGraph::write(&g, &scratch);
    let _ = exec_cypher_on(&eg, "CREATE (:User {id: 500, name: 'uncommitted'})");
    let _ = take_batch_engagements();
    let res = exec_cypher_on(&eg, "MATCH (u:User {id: 500}) RETURN u.name");
    assert_eq!(take_batch_engagements(), 1);
    assert_eq!(res.rows, vec![vec![Value::String("uncommitted".into())]]);
}
