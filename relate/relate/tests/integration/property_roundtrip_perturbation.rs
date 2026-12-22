//! Deterministic perturbation test covering node and relationship property
//! round-trips across `CompactProps` boundaries (0..=129 properties, fresh
//! uninterned keys, `{id, amount, ts}` shapes, diverse value types, varied
//! label sets and relationship types) through in-memory reads, WAL-only
//! reopen, and checkpoint reopen (ADR-0909, ADR-1007).

use std::collections::BTreeMap;
use std::sync::Arc;

use relate::{Connection, Database, Value, ValueMap};

const PROP_COUNTS: [usize; 14] = [0, 1, 2, 3, 7, 15, 16, 31, 32, 63, 64, 127, 128, 129];

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

struct SampleValues {
    date: Value,
    datetime: Value,
    point: Value,
}

impl SampleValues {
    fn from_conn(conn: &mut Connection) -> Self {
        let res = conn
            .query("RETURN date('2025-03-14'), datetime('2025-03-14T12:30:45Z'), point({x: 1.5, y: 2.5})")
            .unwrap();
        let row = &res.rows[0];
        Self {
            date: row[0].clone(),
            datetime: row[1].clone(),
            point: row[2].clone(),
        }
    }

    fn next_value(&self, rng: &mut Rng, seq: usize) -> Value {
        match seq % 11 {
            0 => Value::Int((rng.next_u64() as i64) % 100_000 - 50_000),
            1 => Value::Int(if rng.range(2) == 0 {
                0
            } else {
                (rng.next_u64() & 0x7FFF_FFFF_FFFF) as i64
            }),
            2 => Value::Float(((rng.range(2000) as f64) - 1000.0) * 0.25),
            3 => Value::String(Arc::from("")),
            4 => Value::String(Arc::from(format!("s{}", rng.range(999)))),
            5 => Value::String(Arc::from(format!(
                "2025-03-{:02}T12:30:{:02}Z",
                (seq % 28) + 1,
                seq % 60
            ))),
            6 => Value::String(Arc::from(format!("{}_{}", "long_payload_".repeat(8), seq))),
            7 => Value::Bool(rng.range(2) == 0),
            8 => Value::List(Arc::new(vec![
                Value::Int(seq as i64),
                Value::Int(-(seq as i64) - 1),
                Value::Int((rng.range(500)) as i64),
            ])),
            9 => Value::List(Arc::new(vec![
                Value::String(Arc::from("a")),
                Value::String(Arc::from(format!("item_{seq}"))),
            ])),
            10 => match (seq / 11) % 3 {
                0 => self.date.clone(),
                1 => self.datetime.clone(),
                _ => self.point.clone(),
            },
            _ => unreachable!(),
        }
    }
}

struct ExpectedEntity {
    eid: String,
    props: BTreeMap<String, Value>,
    is_triple_rel: bool,
}

fn build_unique_props(
    rng: &mut Rng,
    samples: &SampleValues,
    prefix: &str,
    count: usize,
) -> BTreeMap<String, Value> {
    let mut props = BTreeMap::new();
    for i in 0..count {
        let suffix = rng.next_u64() & 0xFFFF;
        let key = format!("{prefix}_{i}_{suffix:04x}");
        let val = samples.next_value(rng, i);
        props.insert(key, val);
    }
    props
}

fn verify_entity(conn: &mut Connection, kind: &str, entity: &ExpectedEntity) {
    let pattern = if kind == "node" { "(e)" } else { "()-[e]->()" };

    // 1. Full properties(e) map check in a separate statement.
    let mut params = BTreeMap::new();
    params.insert("eid".into(), Value::String(Arc::from(entity.eid.as_str())));
    let map_res = conn
        .query_with_params(
            &format!("MATCH {pattern} WHERE elementId(e) = $eid RETURN properties(e)"),
            params.clone(),
        )
        .unwrap();
    let expected_map = Value::Map(Arc::new(ValueMap::from(entity.props.clone())));
    assert_eq!(
        map_res.rows,
        vec![vec![expected_map]],
        "{kind} {} properties(e) mismatch (count={})",
        entity.eid,
        entity.props.len()
    );

    if entity.props.is_empty() {
        return;
    }

    // 2. Individual property projections e.<k> for every single key (no silent nulls).
    let keys: Vec<&String> = entity.props.keys().collect();
    let return_items: String = keys
        .iter()
        .map(|k| format!("e.`{k}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let proj_res = conn
        .query_with_params(
            &format!("MATCH {pattern} WHERE elementId(e) = $eid RETURN {return_items}"),
            params.clone(),
        )
        .unwrap();
    let expected_row: Vec<Value> = keys.iter().map(|k| entity.props[*k].clone()).collect();
    assert_eq!(
        proj_res.rows,
        vec![expected_row],
        "{kind} {} individual property read mismatch (count={})",
        entity.eid,
        entity.props.len()
    );

    // 3. WHERE equality filter on the first and last property keys.
    let filter_keys: Vec<&String> = if keys.len() == 1 {
        vec![keys[0]]
    } else {
        vec![keys[0], keys[keys.len() - 1]]
    };
    for fk in filter_keys {
        let mut fparams = params.clone();
        fparams.insert("v".into(), entity.props[fk].clone());
        let where_res = conn
            .query_with_params(
                &format!(
                    "MATCH {pattern} WHERE elementId(e) = $eid AND e.`{fk}` = $v RETURN count(e)"
                ),
                fparams,
            )
            .unwrap();
        assert_eq!(
            where_res.rows,
            vec![vec![Value::Int(1)]],
            "{kind} {} WHERE filter failed on key `{fk}`",
            entity.eid
        );
    }

    // 4. Global WHERE filter without elementId for `{id, amount, ts}` rels.
    if entity.is_triple_rel {
        let mut tparams = BTreeMap::new();
        tparams.insert("id".into(), entity.props["id"].clone());
        tparams.insert("amount".into(), entity.props["amount"].clone());
        tparams.insert("ts".into(), entity.props["ts"].clone());
        let res = conn
            .query_with_params(
                "MATCH ()-[r:PAID]->() WHERE r.id = $id AND r.amount = $amount AND r.ts = $ts RETURN count(r)",
                tparams,
            )
            .unwrap();
        assert_eq!(
            res.rows,
            vec![vec![Value::Int(1)]],
            "global WHERE filter failed for triple rel {}",
            entity.eid
        );
    }
}

fn verify_all(conn: &mut Connection, nodes: &[ExpectedEntity], rels: &[ExpectedEntity]) {
    for n in nodes {
        verify_entity(conn, "node", n);
    }
    for r in rels {
        verify_entity(conn, "rel", r);
    }
}

#[test]
fn property_roundtrip_perturbation_nodes_and_rels_across_wal_and_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db").to_str().unwrap().to_string();

    let mut rng = Rng::new(0xD1CE_CAFE_2026_1007);
    let label_sets: [&str; 4] = ["", ":L0", ":L0:L1", ":L0:L1:L2:L3"];
    let mut nodes: Vec<ExpectedEntity> = Vec::new();
    let mut rels: Vec<ExpectedEntity> = Vec::new();

    // Stage 1: Create all entities and verify in-memory reads.
    {
        let db = Database::open(&path).unwrap();
        let mut conn = db.connect().unwrap();
        let samples = SampleValues::from_conn(&mut conn);

        // Anchor nodes for relationships (0 properties so `id`/`amount`/`ts` stay uninterned).
        let anchor_res = conn
            .query("CREATE (a), (b) RETURN elementId(a), elementId(b)")
            .unwrap();
        let anchor_a = anchor_res.rows[0][0].as_string().unwrap().to_string();
        let anchor_b = anchor_res.rows[0][1].as_string().unwrap().to_string();

        // Create `{id, amount, ts}` relationships FIRST (Int and Float amount) while
        // no other entity has interned `"id"`, `"amount"`, or `"ts"`.
        for (idx, amount) in [Value::Int(5), Value::Float(12.5)].into_iter().enumerate() {
            let props = BTreeMap::from([
                (
                    "id".to_string(),
                    Value::String(Arc::from(format!("tx-{idx}"))),
                ),
                ("amount".to_string(), amount),
                ("ts".to_string(), Value::Int((idx as i64) + 1)),
            ]);
            let mut params = BTreeMap::new();
            params.insert("a".into(), Value::String(Arc::from(anchor_a.as_str())));
            params.insert("b".into(), Value::String(Arc::from(anchor_b.as_str())));
            params.insert(
                "props".into(),
                Value::Map(Arc::new(ValueMap::from(props.clone()))),
            );
            let res = conn
                .query_with_params(
                    "MATCH (a), (b) WHERE elementId(a) = $a AND elementId(b) = $b \
                     CREATE (a)-[r:PAID $props]->(b) RETURN elementId(r)",
                    params,
                )
                .unwrap();
            let eid = res.rows[0][0].as_string().unwrap().to_string();
            rels.push(ExpectedEntity {
                eid,
                props,
                is_triple_rel: true,
            });
        }

        // Create nodes spanning 0..=129 properties and 0/1/2/4 labels.
        for (idx, &count) in PROP_COUNTS.iter().enumerate() {
            let props = build_unique_props(&mut rng, &samples, &format!("nk{idx}"), count);
            let labels = label_sets[idx % label_sets.len()];
            let mut params = BTreeMap::new();
            params.insert(
                "props".into(),
                Value::Map(Arc::new(ValueMap::from(props.clone()))),
            );
            let res = conn
                .query_with_params(
                    &format!("CREATE (n{labels} $props) RETURN elementId(n)"),
                    params,
                )
                .unwrap();
            let eid = res.rows[0][0].as_string().unwrap().to_string();
            nodes.push(ExpectedEntity {
                eid,
                props,
                is_triple_rel: false,
            });
        }

        // Create relationships spanning 0..=129 properties and varied relationship types.
        for (idx, &count) in PROP_COUNTS.iter().enumerate() {
            let props = build_unique_props(&mut rng, &samples, &format!("rk{idx}"), count);
            let rel_type = format!("REL_T{}", idx % 5);
            let mut params = BTreeMap::new();
            params.insert("a".into(), Value::String(Arc::from(anchor_a.as_str())));
            params.insert("b".into(), Value::String(Arc::from(anchor_b.as_str())));
            params.insert(
                "props".into(),
                Value::Map(Arc::new(ValueMap::from(props.clone()))),
            );
            let res = conn
                .query_with_params(
                    &format!(
                        "MATCH (a), (b) WHERE elementId(a) = $a AND elementId(b) = $b \
                         CREATE (a)-[r:{rel_type} $props]->(b) RETURN elementId(r)"
                    ),
                    params,
                )
                .unwrap();
            let eid = res.rows[0][0].as_string().unwrap().to_string();
            rels.push(ExpectedEntity {
                eid,
                props,
                is_triple_rel: false,
            });
        }

        verify_all(&mut conn, &nodes, &rels);
    }

    // Stage 2: Reopen from WAL only, verify every entity, then checkpoint.
    {
        let db = Database::open(&path).unwrap();
        let mut conn = db.connect().unwrap();
        verify_all(&mut conn, &nodes, &rels);
        let cp = conn.query("CALL db.checkpoint()").unwrap();
        assert_eq!(cp.rows[0][0], Value::Bool(true));
    }

    // Stage 3: Reopen from checkpoint on disk and verify every entity again.
    {
        let db = Database::open(&path).unwrap();
        let mut conn = db.connect().unwrap();
        verify_all(&mut conn, &nodes, &rels);
    }
}
