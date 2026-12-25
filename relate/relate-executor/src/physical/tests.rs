use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_front::parse_and_lower;
use relate_planner::{plan, LogicalPlan};

use super::plan::{LookupKey, PhysicalOp};
use super::try_compile_physical;
use crate::consumer::{BatchFlow, RowConsumer, StreamSink};
use crate::exec::test_support::exec_autocommit;
use crate::exec::{execute_read_at, execute_read_streaming_at, ExecRequest, ReadAdmission};
use crate::graph::Graph;

pub(super) fn plan_query(cypher: &str) -> LogicalPlan {
    let q = parse_and_lower(cypher).expect("parse and lower");
    plan(q, &mut |_| false).expect("plan")
}

struct TestConsumer {
    columns: Vec<String>,
    batches: Vec<Vec<Vec<Value>>>,
    stop_after_batches: Option<usize>,
}

impl TestConsumer {
    fn new(stop_after_batches: Option<usize>) -> Self {
        Self {
            columns: Vec::new(),
            batches: Vec::new(),
            stop_after_batches,
        }
    }

    fn rows(&self) -> Vec<Vec<Value>> {
        self.batches.iter().flatten().cloned().collect()
    }
}

impl RowConsumer for TestConsumer {
    fn columns(&mut self, columns: &[String]) -> Result<()> {
        self.columns = columns.to_vec();
        Ok(())
    }

    fn batch(&mut self, rows: Vec<Vec<Value>>) -> Result<BatchFlow> {
        self.batches.push(rows);
        if let Some(stop) = self.stop_after_batches {
            if self.batches.len() >= stop {
                return Ok(BatchFlow::Stop);
            }
        }
        Ok(BatchFlow::Continue)
    }
}

#[test]
fn constant_project_literal_and_paging() {
    let g = Graph::default();
    let schema = g.schema_snapshot();

    // RETURN 1 AS a, 'hello' AS b
    let lp = plan_query("RETURN 1 AS a, 'hello' AS b");
    let phys = try_compile_physical(&lp, &g, &schema).expect("must compile");
    assert_eq!(&*phys.columns, &["a", "b"]);
    assert!(matches!(phys.root, PhysicalOp::ConstantProject { .. }));
    assert!(phys.estimated_bytes() > 0);

    let pin = g.pin_now().unwrap();
    let params = BTreeMap::new();
    let admission = ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &params,
            query_text: "RETURN 1 AS a, 'hello' AS b",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    };
    let res = execute_read_at(&admission).expect("execution succeeds");
    assert_eq!(res.columns, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(
        res.rows,
        vec![vec![Value::Int(1), Value::String("hello".into())]]
    );

    // LIMIT / SKIP
    let lp_skip = plan_query("RETURN 1 AS x SKIP 1");
    let phys_skip = try_compile_physical(&lp_skip, &g, &schema).expect("must compile");
    assert!(matches!(
        phys_skip.root,
        PhysicalOp::Limit {
            skip: 1,
            limit: None,
            ..
        }
    ));
    let res_skip = execute_read_at(&ReadAdmission {
        request: ExecRequest {
            plan: &lp_skip,
            physical: Some(&phys_skip),
            ..admission.request
        },
        ..admission
    })
    .expect("exec");
    assert!(res_skip.rows.is_empty());

    let lp_lim0 = plan_query("RETURN 1 AS x LIMIT 0");
    let phys_lim0 = try_compile_physical(&lp_lim0, &g, &schema).expect("must compile");
    assert!(matches!(
        phys_lim0.root,
        PhysicalOp::Limit {
            skip: 0,
            limit: Some(0),
            ..
        }
    ));
    let res_lim0 = execute_read_at(&ReadAdmission {
        request: ExecRequest {
            plan: &lp_lim0,
            physical: Some(&phys_lim0),
            ..admission.request
        },
        ..admission
    })
    .expect("exec");
    assert!(res_lim0.rows.is_empty());
}

#[test]
fn constant_project_params_and_missing_error() {
    let g = Graph::default();
    let schema = g.schema_snapshot();
    let pin = g.pin_now().unwrap();

    let lp = plan_query("RETURN $x AS val");
    let phys = try_compile_physical(&lp, &g, &schema).expect("must compile");

    // With parameter provided
    let mut params = BTreeMap::new();
    params.insert("x".to_string(), Value::Int(42));
    let res = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &params,
            query_text: "RETURN $x AS val",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("exec");
    assert_eq!(res.rows, vec![vec![Value::Int(42)]]);

    // With missing parameter
    let empty_params = BTreeMap::new();
    let Err(err) = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &empty_params,
            query_text: "RETURN $x AS val",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    }) else {
        panic!("expected missing parameter error");
    };
    assert!(err.to_string().contains("Expected parameter(s): x"));
}

#[test]
fn node_index_seek_literal_and_param() {
    let g = Graph::default();
    let _ = exec_autocommit(
        &g,
        "CREATE (n:Person {id: 1, name: 'Alice'}), (m:Person {id: 2, name: 'Bob'})",
    );
    let _ = exec_autocommit(&g, "CREATE INDEX FOR (n:Person) ON (n.id)");

    let schema = g.schema_snapshot();
    let pin = g.pin_now().unwrap();

    // Inline property index seek with literal
    let lp = plan_query("MATCH (n:Person {id: 1}) RETURN n.name AS name, n.missing AS missing");
    let phys = try_compile_physical(&lp, &g, &schema).expect("must compile");
    match &phys.root {
        PhysicalOp::Project { input, .. } => match input.as_ref() {
            PhysicalOp::NodeIndexSeek {
                label,
                key,
                lookup,
                out_slot,
            } => {
                assert_eq!(&**label, "Person");
                assert_eq!(&**key, "id");
                assert_eq!(lookup, &LookupKey::Literal(Value::Int(1)));
                assert_eq!(*out_slot, 0);
            }
            other => panic!("expected NodeIndexSeek, got {other:?}"),
        },
        other => panic!("expected Project, got {other:?}"),
    }

    let params = BTreeMap::new();
    let res = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &params,
            query_text: "MATCH (n:Person {id: 1}) RETURN n.name AS name, n.missing AS missing",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("exec");
    assert_eq!(res.columns, vec!["name".to_string(), "missing".to_string()]);
    assert_eq!(
        res.rows,
        vec![vec![Value::String("Alice".into()), Value::Null]]
    );

    // WHERE clause index seek with $param
    let lp_param = plan_query("MATCH (n:Person) WHERE n.id = $pid RETURN n.name AS name");
    let phys_param = try_compile_physical(&lp_param, &g, &schema).expect("must compile");
    match &phys_param.root {
        PhysicalOp::Project { input, .. } => match input.as_ref() {
            PhysicalOp::NodeIndexSeek { lookup, .. } => {
                assert_eq!(lookup, &LookupKey::Param("pid".into()));
            }
            other => panic!("expected NodeIndexSeek, got {other:?}"),
        },
        other => panic!("expected Project, got {other:?}"),
    }

    let mut param_map = BTreeMap::new();
    param_map.insert("pid".to_string(), Value::Int(2));
    let res_param = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp_param,
            params: &param_map,
            query_text: "MATCH (n:Person) WHERE n.id = $pid RETURN n.name AS name",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys_param),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("exec");
    assert_eq!(res_param.rows, vec![vec![Value::String("Bob".into())]]);

    // Null parameter returns 0 rows
    let mut null_param_map = BTreeMap::new();
    null_param_map.insert("pid".to_string(), Value::Null);
    let res_null = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp_param,
            params: &null_param_map,
            query_text: "MATCH (n:Person) WHERE n.id = $pid RETURN n.name AS name",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys_param),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("exec");
    assert!(res_null.rows.is_empty());
}

#[test]
fn node_scan_with_predicate_bytecode_filter() {
    let g = Graph::default();
    let _ = exec_autocommit(
        &g,
        "CREATE (a:Item {val: 10, tag: 'x'}), (b:Item {val: 20, tag: 'y'}), (c:Item {val: 30, tag: 'x'})",
    );

    let schema = g.schema_snapshot();
    let pin = g.pin_now().unwrap();

    // Label scan with range WHERE predicate (no equality -> NodeScan + Filter)
    let lp_range = plan_query("MATCH (n:Item) WHERE n.val > 15 AND n.val < 35 RETURN n.val AS v");
    let phys_range = try_compile_physical(&lp_range, &g, &schema).expect("must compile");
    match &phys_range.root {
        PhysicalOp::Project { input, .. } => match input.as_ref() {
            PhysicalOp::Filter { input, slot, .. } => {
                assert_eq!(*slot, 0);
                assert!(
                    matches!(input.as_ref(), PhysicalOp::NodeScan { label: Some(l), .. } if &**l == "Item")
                );
            }
            other => panic!("expected Filter over NodeScan, got {other:?}"),
        },
        other => panic!("expected Project, got {other:?}"),
    }

    // Labelled equality predicate without a declared index routes to NodeIndexSeek
    // (served via lazy property postings) with residual range predicate in Filter.
    let lp = plan_query("MATCH (n:Item) WHERE n.val > 15 AND n.tag = 'x' RETURN n.val AS v");
    let phys = try_compile_physical(&lp, &g, &schema).expect("must compile");
    match &phys.root {
        PhysicalOp::Project { input, .. } => match input.as_ref() {
            PhysicalOp::Filter { input, slot, .. } => {
                assert_eq!(*slot, 0);
                assert!(
                    matches!(input.as_ref(), PhysicalOp::NodeIndexSeek { label, key, .. } if &**label == "Item" && &**key == "tag")
                );
            }
            other => panic!("expected Filter over NodeIndexSeek, got {other:?}"),
        },
        other => panic!("expected Project, got {other:?}"),
    }

    let params = BTreeMap::new();
    let res = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &params,
            query_text: "MATCH (n:Item) WHERE n.val > 15 AND n.tag = 'x' RETURN n.val AS v",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("exec");
    assert_eq!(res.rows, vec![vec![Value::Int(30)]]);

    // Unlabelled node scan
    let lp_unlabelled = plan_query("MATCH (n) WHERE n.tag = 'y' RETURN n.val AS v");
    let phys_unlabelled = try_compile_physical(&lp_unlabelled, &g, &schema).expect("must compile");
    match &phys_unlabelled.root {
        PhysicalOp::Project { input, .. } => match input.as_ref() {
            PhysicalOp::Filter { input, .. } => {
                assert!(matches!(
                    input.as_ref(),
                    PhysicalOp::NodeScan { label: None, .. }
                ));
            }
            other => panic!("expected Filter over unlabelled NodeScan, got {other:?}"),
        },
        other => panic!("expected Project, got {other:?}"),
    }
    let res_unlabelled = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp_unlabelled,
            params: &params,
            query_text: "MATCH (n) WHERE n.tag = 'y' RETURN n.val AS v",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys_unlabelled),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("exec");
    assert_eq!(res_unlabelled.rows, vec![vec![Value::Int(20)]]);
}

#[test]
fn streaming_execution_continue_and_stop() {
    let g = Graph::default();
    let _ = exec_autocommit(
        &g,
        "CREATE (n:Num {v: 1}), (m:Num {v: 2}), (p:Num {v: 3}), (q:Num {v: 4})",
    );
    let schema = g.schema_snapshot();
    let pin = g.pin_now().unwrap();

    let lp = plan_query("MATCH (n:Num) RETURN n.v AS v");
    let phys = try_compile_physical(&lp, &g, &schema).expect("must compile");
    let params = BTreeMap::new();

    // Stream with BatchFlow::Continue
    let mut consumer = TestConsumer::new(None);
    let mut sink = StreamSink::new(&mut consumer);
    let res = execute_read_streaming_at(
        &ReadAdmission {
            graph: &g,
            snapshot_ts: pin.ts(),
            schema: &schema,
            request: ExecRequest {
                plan: &lp,
                params: &params,
                query_text: "MATCH (n:Num) RETURN n.v AS v",
                principal: None,
                batch_commit: None,
                plan_metrics: None,
                tx_registry: None,
                query_progress: None,
                physical: Some(&phys),
            },
            cancel: None,
            ontology_document: None,
        },
        &mut sink,
    )
    .expect("streaming succeeds");

    assert!(res.rows.is_empty(), "streamed QueryResult has empty rows");
    assert_eq!(consumer.columns, vec!["v".to_string()]);
    assert_eq!(consumer.rows().len(), 4);

    // Stream with BatchFlow::Stop
    let mut stop_consumer = TestConsumer::new(Some(1));
    let mut stop_sink = StreamSink::new(&mut stop_consumer);
    let Err(err) = execute_read_streaming_at(
        &ReadAdmission {
            graph: &g,
            snapshot_ts: pin.ts(),
            schema: &schema,
            request: ExecRequest {
                plan: &lp,
                params: &params,
                query_text: "MATCH (n:Num) RETURN n.v AS v",
                principal: None,
                batch_commit: None,
                plan_metrics: None,
                tx_registry: None,
                query_progress: None,
                physical: Some(&phys),
            },
            cancel: None,
            ontology_document: None,
        },
        &mut stop_sink,
    ) else {
        panic!("expected cancelled error");
    };
    assert!(matches!(err, Error::Cancelled));
}

/// One physical plan's operator kinds in pre-order — the shape a store tier
/// must never change.
pub(super) fn operator_kinds(op: &PhysicalOp, out: &mut Vec<&'static str>) {
    match op {
        PhysicalOp::ConstantProject { .. } => out.push("ConstantProject"),
        PhysicalOp::NodeIndexSeek { .. } => out.push("NodeIndexSeek"),
        PhysicalOp::NodeScan { .. } => out.push("NodeScan"),
        PhysicalOp::Filter { .. } => out.push("Filter"),
        PhysicalOp::Count { .. } => out.push("Count"),
        PhysicalOp::GroupedCount { .. } => out.push("GroupedCount"),
        PhysicalOp::Project { .. } => out.push("Project"),
        PhysicalOp::Limit { .. } => out.push("Limit"),
    }
    if let PhysicalOp::Filter { input, .. }
    | PhysicalOp::Count { input }
    | PhysicalOp::GroupedCount { input, .. }
    | PhysicalOp::Project { input, .. }
    | PhysicalOp::Limit { input, .. } = op
    {
        operator_kinds(input, out);
    }
}

/// The physical path's plan shape: a plain scan projection, an inline pattern
/// predicate, the same predicate as a clause `WHERE`, a `$param` value, a
/// reversed comparison operand and a two-property predicate all lower to one
/// `Project → Filter → NodeScan` chain — none declines to the walker — and an
/// attached property store leaves the shape unchanged (the store gate is the
/// executor's at read time, never the lowering's). The store-on versus
/// store-off `PROFILE` invariant rides the parity binary's plan-shape test.
#[test]
fn plan_shape_over_perturbations_stays_physical_with_and_without_a_store() {
    let g = Graph::default();
    let _ = exec_autocommit(&g, "CREATE (:P {i: 5, s: 'x'}), (:P {i: 7, s: 'y'})");
    let schema = g.schema_snapshot();
    const CASES: [&str; 7] = [
        "MATCH (n:P) RETURN n.i AS v",
        "MATCH (n:P {i: 5}) RETURN n.i AS v",
        "MATCH (n:P WHERE n.i = 5) RETURN n.i AS v",
        "MATCH (n:P WHERE n.i = $lim) RETURN n.i AS v",
        "MATCH (n:P WHERE 3 < n.i) RETURN n.i AS v",
        "MATCH (n:P WHERE n.i > 3) RETURN n.i AS v",
        "MATCH (n:P WHERE n.i > 3 AND n.s <> 'x') RETURN n.i AS v",
    ];
    let shapes = || {
        CASES
            .iter()
            .map(|cypher| {
                let lp = plan_query(cypher);
                let phys = try_compile_physical(&lp, &g, &schema).unwrap_or_else(|| {
                    panic!("the physical path declined to the walker: {cypher}")
                });
                let mut kinds = Vec::new();
                operator_kinds(&phys.root, &mut kinds);
                kinds
            })
            .collect::<Vec<_>>()
    };

    // The equality spellings share one `NodeIndexSeek` (the lazy postings
    // serve them undeclared), and the residual predicates stay in the one
    // `Filter` over the scan.
    let store_off = shapes();
    let expected: [&[&str]; 7] = [
        &["Project", "NodeScan"],
        &["Project", "NodeIndexSeek"],
        &["Project", "NodeIndexSeek"],
        &["Project", "NodeIndexSeek"],
        &["Project", "Filter", "NodeScan"],
        &["Project", "Filter", "NodeScan"],
        &["Project", "Filter", "NodeScan"],
    ];
    for ((cypher, kinds), expected) in CASES.iter().zip(&store_off).zip(expected) {
        assert_eq!(
            kinds.as_slice(),
            expected,
            "the physical shape moved: {cypher}"
        );
    }
    // The inline predicate, the clause `WHERE` and the `$param` value are
    // one equality; the reversed comparison operand is the forward one.
    assert_eq!(store_off[1], store_off[2], "inline vs clause WHERE");
    assert_eq!(store_off[1], store_off[3], "$param vs literal");
    assert_eq!(store_off[4], store_off[5], "reversed vs forward comparison");

    // A store that serves every read answers through the executor's gather;
    // the lowering sees no store at all.
    let ki = g.interned_id("i").unwrap();
    assert!(
        g.attach_prop_store(std::sync::Arc::new(crate::graph::test_support::TestStore {
            kids: vec![ki],
            values: BTreeMap::new(),
            ..Default::default()
        }))
    );
    assert_eq!(shapes(), store_off, "the store moved the physical shape");
}

/// The count operator's plan shape over the predicate perturbations: a bare
/// count, an inline pattern predicate vs a clause `WHERE`, `$param` vs literal,
/// a mirrored comparison operand, `OR`, `NOT` and a two-property predicate all
/// lower to a `Count` over the same scan/filter chain — none declines to the
/// walker. The inline equality, the clause equality and the `$param` spelling
/// land on one `Count → NodeIndexSeek`; the range, mirrored, `OR`, `NOT` and
/// two-property spellings land on one `Count → Filter → NodeScan`.
#[test]
fn count_plan_shape_over_perturbations_stays_physical() {
    let g = Graph::default();
    let _ = exec_autocommit(&g, "CREATE (:P {i: 5, s: 'x'}), (:P {i: 7, s: 'y'})");
    let schema = g.schema_snapshot();
    let shape = |cypher: &str| {
        let lp = plan_query(cypher);
        let phys = try_compile_physical(&lp, &g, &schema)
            .unwrap_or_else(|| panic!("the physical count declined to the walker: {cypher}"));
        let mut kinds = Vec::new();
        operator_kinds(&phys.root, &mut kinds);
        kinds
    };

    let bare = shape("MATCH (n:P) RETURN count(n) AS c");
    let range = shape("MATCH (n:P) WHERE n.i > 3 RETURN count(n) AS c");
    let inline = shape("MATCH (n:P {i: 5}) RETURN count(n) AS c");
    let clause = shape("MATCH (n:P WHERE n.i = 5) RETURN count(n) AS c");
    let param = shape("MATCH (n:P) WHERE n.i = $lim RETURN count(n) AS c");
    let mirrored = shape("MATCH (n:P) WHERE 3 < n.i RETURN count(n) AS c");
    let or = shape("MATCH (n:P) WHERE n.i = 5 OR n.i = 7 RETURN count(n) AS c");
    let not = shape("MATCH (n:P) WHERE NOT n.i = 5 RETURN count(n) AS c");
    let two_prop = shape("MATCH (n:P) WHERE n.i > 3 AND n.s <> 'x' RETURN count(n) AS c");

    assert_eq!(bare, ["Count", "NodeScan"]);
    assert_eq!(range, ["Count", "Filter", "NodeScan"]);
    for (spelling, kinds) in [("inline", &inline), ("clause", &clause), ("param", &param)] {
        assert_eq!(
            kinds,
            &["Count", "NodeIndexSeek"],
            "equality spelling {spelling} moved the count's operator"
        );
    }
    assert_eq!(inline, clause, "inline vs clause WHERE");
    assert_eq!(clause, param, "$param vs literal");
    assert_eq!(mirrored, range, "reversed vs forward comparison");
    assert_eq!(or, range, "OR vs the plain filter chain");
    assert_eq!(not, range, "NOT vs the plain filter chain");
    assert_eq!(two_prop, range, "two-property predicate vs one");
    // Every perturbation keeps the count as its root operator.
    for kinds in [
        &bare, &range, &inline, &clause, &param, &mirrored, &or, &not, &two_prop,
    ] {
        assert_eq!(kinds.first(), Some(&"Count"), "the count root moved");
    }
}

/// The physical count answers exactly the interpreter's rows store-off across
/// the folded shapes — a bare count, a range, an equality clause and inline
/// form, a `$param`, `OR`, `NOT`, a two-property predicate, a zero answer and
/// `LIMIT 0` — proving the new operator is a faster equivalent, never a
/// different answer.
#[test]
fn store_off_count_matches_the_interpreter() {
    let g = Graph::default();
    let _ = exec_autocommit(
        &g,
        "CREATE (:P {i: 5, s: 'x'}), (:P {i: 7, s: 'y'}), (:P {i: 5, s: 'z'})",
    );
    let schema = g.schema_snapshot();
    let params = BTreeMap::from([("lim".to_string(), Value::Int(5))]);
    let pin = g.pin_now().unwrap();

    for q in [
        "MATCH (n:P) RETURN count(n) AS c",
        "MATCH (n:P) RETURN count(*) AS c",
        "MATCH (n:P) WHERE n.i > 3 RETURN count(n) AS c",
        "MATCH (n:P {i: 5}) RETURN count(n) AS c",
        "MATCH (n:P WHERE n.i = 5) RETURN count(n) AS c",
        "MATCH (n:P) WHERE n.i = $lim RETURN count(n) AS c",
        "MATCH (n:P) WHERE n.i = 5 OR n.s = 'y' RETURN count(n) AS c",
        "MATCH (n:P) WHERE NOT n.i = 5 RETURN count(n) AS c",
        "MATCH (n:P) WHERE n.i > 3 AND n.s <> 'x' RETURN count(n) AS c",
        "MATCH (n:P) WHERE n.i > 100 RETURN count(n) AS c",
        "MATCH (n:P) RETURN count(n) AS c LIMIT 0",
    ] {
        let lp = plan_query(q);
        let phys = try_compile_physical(&lp, &g, &schema).expect("count must lower to physical");
        let phys_res = execute_read_at(&ReadAdmission {
            graph: &g,
            snapshot_ts: pin.ts(),
            schema: &schema,
            request: ExecRequest {
                plan: &lp,
                params: &params,
                query_text: q,
                principal: None,
                batch_commit: None,
                plan_metrics: None,
                physical: Some(&phys),
                tx_registry: None,
                query_progress: None,
            },
            cancel: None,
            ontology_document: None,
        })
        .expect("physical count runs");
        let interp_res = crate::exec::test_support::try_exec_cypher_params(&g, q, &params).unwrap();
        assert_eq!(phys_res.columns, interp_res.columns, "columns for {q}");
        assert_eq!(phys_res.rows, interp_res.rows, "rows for {q}");
    }
}

#[test]
fn fallback_none_for_unsupported_shapes() {
    let g = Graph::default();
    let schema = g.schema_snapshot();

    // Write mutation
    let lp_write = plan_query("CREATE (n:Person {name: 'Eve'}) RETURN n");
    assert!(try_compile_physical(&lp_write, &g, &schema).is_none());

    // ORDER BY
    let lp_order = plan_query("MATCH (n:Person) RETURN n.name ORDER BY n.name");
    assert!(try_compile_physical(&lp_order, &g, &schema).is_none());

    // A plain row count compiles (the count operator folds it); every other
    // aggregate shape still declines explicitly to the interpreter.
    assert!(
        try_compile_physical(&plan_query("MATCH (n:Person) RETURN count(n)"), &g, &schema)
            .is_some()
    );
    assert!(
        try_compile_physical(&plan_query("MATCH (n:Person) RETURN count(*)"), &g, &schema)
            .is_some()
    );
    // The grouped row count compiles: one supported key beside a row count.
    assert!(try_compile_physical(
        &plan_query("MATCH (n:Person) RETURN n.name, count(*)"),
        &g,
        &schema
    )
    .is_some());
    assert!(try_compile_physical(
        &plan_query("MATCH (n:Person) RETURN id(n), count(n)"),
        &g,
        &schema
    )
    .is_some());
    for declined in [
        // A non-count aggregate.
        "MATCH (n:Person) RETURN sum(n.age)",
        "MATCH (n:Person) RETURN avg(n.age)",
        "MATCH (n:Person) RETURN min(n.age)",
        // A property count is not a node-row count.
        "MATCH (n:Person) RETURN count(n.name)",
        // A DISTINCT count is not the folded shape.
        "MATCH (n:Person) RETURN count(DISTINCT n)",
        // A count folded into a larger expression, and two aggregates.
        "MATCH (n:Person) RETURN count(n) + 1",
        "MATCH (n:Person) RETURN count(n), count(*)",
    ] {
        assert!(
            try_compile_physical(&plan_query(declined), &g, &schema).is_none(),
            "expected a decline: {declined}"
        );
    }

    // Multi-hop pattern
    let lp_multihop = plan_query("MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN a.name");
    assert!(try_compile_physical(&lp_multihop, &g, &schema).is_none());

    // UNION
    let lp_union = plan_query("RETURN 1 AS x UNION RETURN 2 AS x");
    assert!(try_compile_physical(&lp_union, &g, &schema).is_none());

    // DISTINCT
    let lp_distinct = plan_query("RETURN DISTINCT 1 AS x");
    assert!(try_compile_physical(&lp_distinct, &g, &schema).is_none());

    // OPTIONAL MATCH
    let lp_opt = plan_query("OPTIONAL MATCH (n:Person) RETURN n");
    assert!(try_compile_physical(&lp_opt, &g, &schema).is_none());
}

#[test]
fn lookup_single_prop_at_parity_with_lookup_nodes_at() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE INDEX FOR (p:Person) ON (p.id)").unwrap();
    exec_autocommit(&g, "CREATE INDEX FOR (p:Person) ON (p.name)").unwrap();
    exec_autocommit(&g, "CREATE INDEX FOR (p:Person) ON (p.val)").unwrap();

    exec_autocommit(
        &g,
        "CREATE (:Person {id: 1, name: 'Alice', val: 1.0, unindexed: 'match_me'}),
                (:Person {id: 2, name: 'Bob', val: 1, unindexed: 'other'}),
                (:Person {id: 3, name: 'Charlie', val: 1.0, unindexed: 'match_me'}),
                (:Person {id: 4, name: 'Dave', val: 2})",
    )
    .unwrap();

    let pin = g.pin_now().unwrap();
    let ts = pin.ts();

    let check_parity = |label: &str, key: &str, val: &Value| {
        let single = g.lookup_single_prop_at(label, key, val, ts);
        let multi = g
            .lookup_nodes_at(
                &[label.to_string()],
                &BTreeMap::from([(key.to_string(), val.clone())]),
                ts,
            )
            .unwrap_or_default();
        assert_eq!(
            single, multi,
            "parity mismatch for label={label}, key={key}, val={val:?}"
        );
        single
    };

    // 1. exact int/string match
    let alice = check_parity("Person", "id", &Value::Int(1));
    assert_eq!(alice.len(), 1);
    let bob = check_parity("Person", "name", &Value::String("Bob".into()));
    assert_eq!(bob.len(), 1);

    // 2. miss
    let miss_id = check_parity("Person", "id", &Value::Int(999));
    assert!(miss_id.is_empty());
    let miss_name = check_parity("Person", "name", &Value::String("NonExistent".into()));
    assert!(miss_name.is_empty());

    // 3. multiple matches (ascending order)
    let multiple = check_parity("Person", "val", &Value::Int(1));
    assert_eq!(multiple.len(), 3);
    assert!(
        multiple.windows(2).all(|w| w[0] < w[1]),
        "must be in strictly ascending order: {multiple:?}"
    );

    // 4. Cypher cross-type equality (1 vs 1.0)
    let by_int = check_parity("Person", "val", &Value::Int(1));
    let by_float = check_parity("Person", "val", &Value::Float(1.0));
    assert_eq!(by_int, by_float);
    assert_eq!(by_int.len(), 3);

    // 5. Value::Null and f64::NAN returning empty
    let null_res = check_parity("Person", "id", &Value::Null);
    assert!(null_res.is_empty());
    let nan_res = check_parity("Person", "val", &Value::Float(f64::NAN));
    assert!(nan_res.is_empty());

    // 6. uninterned label or key returning empty
    let uninterned_label = check_parity("NeverInternedLabel", "id", &Value::Int(1));
    assert!(uninterned_label.is_empty());
    let uninterned_key = check_parity("Person", "neverInternedKey", &Value::Int(1));
    assert!(uninterned_key.is_empty());

    // 7. unindexed fallback returning exact matches
    let unindexed_matches = check_parity("Person", "unindexed", &Value::String("match_me".into()));
    assert_eq!(unindexed_matches.len(), 2);
    assert_eq!(unindexed_matches, vec![alice[0], multiple[2]]);
}

#[test]
fn node_id_element_id_labels_and_limit_zero_parity() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE INDEX FOR (u:User) ON (u.id)").unwrap();
    exec_autocommit(
        &g,
        "CREATE (:User:Active {id: 1, name: 'Alice'}), (:User {id: 2, name: 'Bob'})",
    )
    .unwrap();
    let schema = g.schema_snapshot();
    let params = BTreeMap::from([("id".to_string(), Value::Int(1))]);

    for q in [
        "MATCH (u:User {id: $id}) RETURN u.name, id(u), elementId(u), labels(u)",
        "MATCH (u:User) WHERE u.id = $id RETURN u.name, id(u), elementId(u), labels(u)",
        "MATCH (u:User WHERE u.id = $id) RETURN u.name, id(u), elementId(u), labels(u)",
        "MATCH (u:User) RETURN u.name LIMIT 0",
    ] {
        let lp = plan_query(q);
        let phys = try_compile_physical(&lp, &g, &schema).expect("must lower to physical plan");
        let pin = g.pin_now().unwrap();
        let admission = ReadAdmission {
            graph: &g,
            snapshot_ts: pin.ts(),
            schema: &schema,
            request: ExecRequest {
                plan: &lp,
                params: &params,
                query_text: q,
                principal: None,
                batch_commit: None,
                plan_metrics: None,
                tx_registry: None,
                query_progress: None,
                physical: Some(&phys),
            },
            cancel: None,
            ontology_document: None,
        };
        let phys_res = execute_read_at(&admission).unwrap();
        let interp_res = crate::exec::test_support::try_exec_cypher_params(&g, q, &params).unwrap();
        assert_eq!(phys_res.columns, interp_res.columns, "columns for {q}");
        assert_eq!(phys_res.rows, interp_res.rows, "rows for {q}");
    }
}

#[test]
fn pattern_prop_param_rejects_non_storable_value() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE (:User {id: 1, name: 'Alice'})").unwrap();
    let schema = g.schema_snapshot();
    let q = "MATCH (u:User {id: $v}) RETURN u.name";
    let lp = plan_query(q);
    let phys = try_compile_physical(&lp, &g, &schema).expect("must lower to physical plan");
    let pin = g.pin_now().unwrap();
    let nested_list = Value::List(vec![Value::List(vec![Value::Int(1)].into())].into());
    let params = BTreeMap::from([("v".to_string(), nested_list)]);
    let Err(err) = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &params,
            query_text: q,
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    }) else {
        panic!("expected InvalidPropertyType error");
    };
    assert!(
        err.to_string().contains("InvalidPropertyType"),
        "expected InvalidPropertyType, got {err}"
    );
}
