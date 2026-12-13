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

fn plan_query(cypher: &str) -> LogicalPlan {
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

    // Label scan with WHERE predicate (no index on val or tag)
    let lp = plan_query("MATCH (n:Item) WHERE n.val > 15 AND n.tag = 'x' RETURN n.val AS v");
    let phys = try_compile_physical(&lp, &g, &schema).expect("must compile");
    match &phys.root {
        PhysicalOp::Project { input, .. } => match input.as_ref() {
            PhysicalOp::Filter { input, slot, .. } => {
                assert_eq!(*slot, 0);
                assert!(
                    matches!(input.as_ref(), PhysicalOp::NodeScan { label: Some(l), .. } if &**l == "Item")
                );
            }
            other => panic!("expected Filter, got {other:?}"),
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

    // Aggregate
    let lp_agg = plan_query("MATCH (n:Person) RETURN count(n)");
    assert!(try_compile_physical(&lp_agg, &g, &schema).is_none());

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
