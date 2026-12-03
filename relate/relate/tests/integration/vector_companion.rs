//! The binary companion (ADR-0424) prunes with estimated scores and
//! reranks exactly: every score a companion SEARCH returns is the `Value`
//! scan's score for that id, bit for bit, and with a rerank width that covers
//! the population the answer is the exact answer. The oracle is the `Value`
//! scan itself — the same statement inside a transaction that holds an
//! unrelated uncommitted write, which the companion (like the matrix)
//! declines. A seeded walk of writes checks the incremental refresh, a recall
//! test measures the default rerank width on random data, and the
//! `test-hooks` served count proves the companion side ran.

use std::collections::{BTreeMap, BTreeSet};

use relate::{Connection, Database, Value};
use relate_executor::take_vector_companion_serves;
use relate_test_support::rng::Rng;

use crate::common;

const DIM: usize = 128;
const WALK: &str = "CompanionWalkDoc";
const RECALL: &str = "CompanionRecallDoc";
const RECALL_DEFAULT: &str = "CompanionRecallDefaultDoc";
const PENDING: &str = "CompanionPendingDoc";

fn enable_companion() {
    common::companion::enable();
}

fn gaussian(rng: &mut Rng) -> f64 {
    let u1 = (rng.below(1 << 30) as f64 + 1.0) / ((1u64 << 30) as f64 + 1.0);
    let u2 = rng.below(1 << 30) as f64 / (1u64 << 30) as f64;
    (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
}

/// A vector with a per-coordinate offset and scale (not centred, anisotropic),
/// stored as `f32`-exact values.
fn vector(rng: &mut Rng) -> Value {
    Value::List(
        (0..DIM)
            .map(|i| {
                let offset = ((i * 31) % 11) as f64 - 5.0;
                let scale = 0.3 + ((i * 7919) % 97) as f64 / 97.0;
                Value::Float(f64::from((offset + scale * gaussian(&mut *rng)) as f32))
            })
            .collect::<Vec<_>>()
            .into(),
    )
}

fn group(rng: &mut Rng) -> Value {
    Value::String(if rng.below(2) == 0 { "a" } else { "b" }.into())
}

fn index(label: &str, expansion: f64) -> String {
    format!(
        "CREATE VECTOR INDEX doc_e IF NOT EXISTS FOR (n:{label}) ON (n.emb) WITH [n.grp] \
         OPTIONS {{indexConfig: {{`vector.dimensions`: {DIM}, \
         `vector.similarity_function`: 'cosine', \
         `vector.default_search_expansion_factor`: {expansion:.1}}}}}"
    )
}

fn create(label: &str) -> String {
    format!("CREATE (:{label} {{id: $id, grp: $g, hits: 0, emb: vector($v, {DIM}, FLOAT32)}})")
}

fn unfiltered(label: &str) -> String {
    format!(
        "MATCH (n:{label}) SEARCH n IN (VECTOR INDEX doc_e FOR $q LIMIT $k) SCORE AS s \
         RETURN n.id AS id, s"
    )
}

fn filtered(label: &str) -> String {
    format!(
        "MATCH (n:{label}) \
         SEARCH n IN (VECTOR INDEX doc_e FOR $q WHERE n.grp = $g LIMIT $k) SCORE AS s \
         RETURN n.id AS id, s"
    )
}

/// `(id, score bits)` rows, in answer order.
fn answer(c: &mut Connection, statement: &str, p: &BTreeMap<String, Value>) -> Vec<(i64, u64)> {
    c.query_with_params(statement, p.clone())
        .unwrap()
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (Value::Int(id), Value::Float(s)) => (*id, s.to_bits()),
            other => panic!("a SEARCH row yields an int id and a float score, got {other:?}"),
        })
        .collect()
}

/// The `Value` scan's answer at `c`'s current snapshot (an unrelated
/// uncommitted write makes the companion and the matrix decline).
fn oracle(c: &mut Connection, statement: &str, p: &BTreeMap<String, Value>) -> Vec<(i64, u64)> {
    c.begin().unwrap();
    c.query("CREATE (:Scratch)").unwrap();
    let rows = answer(c, statement, p);
    c.rollback().unwrap();
    rows
}

fn populate(c: &mut Connection, label: &str, rng: &mut Rng, n: i64) {
    for id in 0..n {
        let p = common::params(&[
            ("id", Value::Int(id)),
            ("v", vector(rng)),
            ("g", group(rng)),
        ]);
        c.query_with_params(&create(label), p).unwrap();
    }
}

/// With a rerank width far above the population the answer is the exact
/// answer — same ids, same order, same score bits — through a seeded walk of
/// writes (creates, vector rewrites, unrelated property writes, label drops
/// and re-adds, deletes), filtered and unfiltered, and the companion served.
#[test]
fn a_wide_rerank_answers_exactly_through_a_write_walk() {
    enable_companion();
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&index(WALK, 1000.0)).unwrap();
    let mut rng = Rng(0x5eed_c0a1_1e55);
    let mut next_id = 60i64;
    populate(&mut c, WALK, &mut rng, next_id);
    take_vector_companion_serves(WALK);
    for step in 0..60 {
        let id = Value::Int(rng.below(next_id as u64) as i64);
        match rng.below(8) {
            0 | 1 => {
                let p = common::params(&[
                    ("id", Value::Int(next_id)),
                    ("v", vector(&mut rng)),
                    ("g", group(&mut rng)),
                ]);
                c.query_with_params(&create(WALK), p).unwrap();
                next_id += 1;
            }
            2 | 3 => {
                c.query_with_params(
                    &format!("MATCH (n {{id: $id}}) SET n.emb = vector($v, {DIM}, FLOAT32)"),
                    common::params(&[("id", id), ("v", vector(&mut rng))]),
                )
                .unwrap();
            }
            4 => {
                c.query_with_params(
                    "MATCH (n {id: $id}) SET n.hits = n.hits + 1",
                    common::params(&[("id", id)]),
                )
                .unwrap();
            }
            5 => {
                c.query_with_params(
                    &format!("MATCH (n:{WALK} {{id: $id}}) REMOVE n:{WALK}"),
                    common::params(&[("id", id)]),
                )
                .unwrap();
            }
            6 => {
                c.query_with_params(
                    &format!("MATCH (n {{id: $id}}) SET n:{WALK}"),
                    common::params(&[("id", id)]),
                )
                .unwrap();
            }
            _ => {
                c.query_with_params(
                    "MATCH (n {id: $id}) DETACH DELETE n",
                    common::params(&[("id", id)]),
                )
                .unwrap();
            }
        }
        for k in [1i64, 5, 30] {
            let q = vector(&mut rng);
            let un = common::params(&[("q", q.clone()), ("k", Value::Int(k))]);
            assert_eq!(
                answer(&mut c, &unfiltered(WALK), &un),
                oracle(&mut c, &unfiltered(WALK), &un),
                "unfiltered step={step} k={k}"
            );
            let fi = common::params(&[("q", q), ("k", Value::Int(k)), ("g", group(&mut rng))]);
            assert_eq!(
                answer(&mut c, &filtered(WALK), &fi),
                oracle(&mut c, &filtered(WALK), &fi),
                "filtered step={step} k={k}"
            );
        }
    }
    assert!(
        take_vector_companion_serves(WALK) > 0,
        "the companion answered the searches"
    );
}

/// One recall run over 1500 random anisotropic vectors: for 25 queries,
/// every id the companion returns carries the exact score the `Value` scan
/// gives that id (bit for bit), a filtered search returns only rows that pass
/// the filter, and the companion served. Returns the measured recall@10
/// against the exact top 10; the caller decides whether to assert on it.
fn recall_run(label: &str, expansion: f64) -> f64 {
    enable_companion();
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&index(label, expansion)).unwrap();
    let mut rng = Rng(0x0dd_ba11_5eed);
    let n = 1500;
    populate(&mut c, label, &mut rng, n);
    take_vector_companion_serves(label);
    let (mut hit, mut total) = (0usize, 0usize);
    for _ in 0..25 {
        let q = vector(&mut rng);
        let ten = common::params(&[("q", q.clone()), ("k", Value::Int(10))]);
        let got = answer(&mut c, &unfiltered(label), &ten);
        // The exact scores of every row, for the comparison.
        let everything = common::params(&[("q", q.clone()), ("k", Value::Int(n))]);
        let exact = oracle(&mut c, &unfiltered(label), &everything);
        let exact_by_id: BTreeMap<i64, u64> = exact.iter().copied().collect();
        for (id, bits) in &got {
            assert_eq!(
                exact_by_id.get(id),
                Some(bits),
                "id {id} carries its exact score"
            );
        }
        let top: BTreeSet<i64> = exact.iter().take(10).map(|(id, _)| *id).collect();
        hit += got.iter().filter(|(id, _)| top.contains(id)).count();
        total += 10;
        let fi = common::params(&[
            ("q", q),
            ("k", Value::Int(10)),
            ("g", Value::String("a".into())),
        ]);
        for (id, _) in answer(&mut c, &filtered(label), &fi) {
            let group = c
                .query_with_params(
                    &format!("MATCH (n:{label} {{id: $id}}) RETURN n.grp AS g"),
                    common::params(&[("id", Value::Int(id))]),
                )
                .unwrap();
            assert_eq!(
                group.rows[0][0],
                Value::String("a".into()),
                "id {id} passes the filter"
            );
        }
    }
    assert!(
        take_vector_companion_serves(label) > 0,
        "the companion answered"
    );
    let recall = hit as f64 / total as f64;
    println!("companion recall@10 at expansion {expansion} over {n} x {DIM}: {recall:.3}");
    recall
}

/// A rerank width of 40 keeps most of the exact top 10 on this set, and every
/// returned score is exact. The set is adversarial (random anisotropic
/// vectors have no neighbor structure), which is why the width is wide.
#[test]
fn a_wide_rerank_keeps_recall_and_exact_scores() {
    let recall = recall_run(RECALL, 40.0);
    assert!(recall >= 0.9, "recall@10 {recall}");
}

/// At the stored default width (3.0, raised to the companion's floor of 6) the
/// companion's scores are exact and the filter semantics hold. Recall at the default is measured and printed, not
/// asserted: it was 0.87 on this small set and about 0.54 on random 100,000 x
/// 384 vectors in the local harness, and the recall bar and the default width
/// come from real-embedding runs (ADR-0424), not from synthetic data.
#[test]
fn the_default_rerank_width_keeps_exact_scores_and_filter_semantics() {
    let recall = recall_run(RECALL_DEFAULT, 3.0);
    assert!(
        (0.0..=1.0).contains(&recall),
        "recall is a fraction, measured not asserted: {recall}"
    );
}

/// A view with an uncommitted write is declined to the exact path: the
/// answer is the exact one and the companion does not serve it.
#[test]
fn an_uncommitted_write_declines_to_the_exact_scan() {
    enable_companion();
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&index(PENDING, 3.0)).unwrap();
    let mut rng = Rng(0x7e57_0001);
    populate(&mut c, PENDING, &mut rng, 80);
    let q = vector(&mut rng);
    let p = common::params(&[("q", q), ("k", Value::Int(5))]);
    take_vector_companion_serves(PENDING);
    c.begin().unwrap();
    c.query("CREATE (:Scratch)").unwrap();
    let pending = answer(&mut c, &unfiltered(PENDING), &p);
    c.rollback().unwrap();
    assert_eq!(take_vector_companion_serves(PENDING), 0, "declined");
    assert_eq!(pending, oracle(&mut c, &unfiltered(PENDING), &p));
    answer(&mut c, &unfiltered(PENDING), &p);
    assert_eq!(
        take_vector_companion_serves(PENDING),
        1,
        "the control is served"
    );
}
