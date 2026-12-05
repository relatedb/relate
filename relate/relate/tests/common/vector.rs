//! The vector-SEARCH fixture family: the spelling perturbations one search
//! is asserted under (plain, a `$param` query, the filtered form), the shared
//! query value, and the cached-path differential step. A statement fixture,
//! not a plan probe — `common::plan` owns the plan-tree readers.

use relate::Value;

/// The fixture corpus's dimension: the one width the index DDL, the
/// population and the query coordinates all carry.
pub const FIXTURE_DIM: usize = 4;

/// The query coordinates, held once: the same numbers build the bound
/// parameter and the inline Cypher list, so the spellings cannot drift.
const COORDS: [f64; FIXTURE_DIM] = [1.0, 0.5, 0.0, 0.25];

/// The population's per-coordinate Cypher expressions, one per
/// [`FIXTURE_DIM`] so the carrier width cannot drift from the query's.
const FIXTURE_EXPRS: [&str; FIXTURE_DIM] = [
    "toFloat(i % 5) / 4.0",
    "0.5",
    "toFloat(i % 3) / 2.0",
    "0.25",
];

/// The one `CREATE VECTOR INDEX idx_{label}` DDL the vector-path fixtures
/// build: [`FIXTURE_DIM`] dimensions, cosine, `WITH [n.grp]`, and an optional
/// quantization type (absent keeps the DDL default, BINARY).
pub fn index_ddl(label: &str, quantization: Option<&str>) -> String {
    let quantization = quantization
        .map(|q| format!(", `vector.quantization.type`: '{q}'"))
        .unwrap_or_default();
    format!(
        "CREATE VECTOR INDEX idx_{label} FOR (n:{label}) ON (n.emb) WITH [n.grp] \
         OPTIONS {{indexConfig: {{`vector.dimensions`: {FIXTURE_DIM}, \
         `vector.similarity_function`: 'cosine'{quantization}}}}}"
    )
}

/// The fixture population: 20 `:L` carriers with [`FIXTURE_DIM`]-dimension
/// FLOAT32 vectors and a two-valued `grp`, the corpus every path fixture
/// searches.
pub fn populate(c: &mut relate::Connection, label: &str) {
    let coords = FIXTURE_EXPRS.join(", ");
    c.query(&format!(
        "UNWIND range(0, 19) AS i CREATE (:{label} {{id: i, grp: i % 2, \
         emb: vector([{coords}], {FIXTURE_DIM}, FLOAT32)}})"
    ))
    .unwrap();
}

/// The one SEARCH statement skeleton: `operand` is the query vector or its
/// `$param` binding, `filter` the optional post-`FOR` predicate.
fn search_statement(label: &str, operand: &str, filter: &str, profile: bool) -> String {
    format!(
        "{}MATCH (n:{label}) SEARCH n IN (VECTOR INDEX idx_{label} \
         FOR {operand}{filter} LIMIT 5) SCORE AS s RETURN n.id AS id, s",
        if profile { "PROFILE " } else { "" }
    )
}

/// The one search over `idx_{label}`: the shared [`COORDS`] query, `LIMIT 5`,
/// and the `PROFILE` prefix when `profile` is set.
pub fn plain_search(label: &str, profile: bool) -> String {
    search_statement(label, &format!("{COORDS:?}"), "", profile)
}

/// The three spellings of one vector search over `idx_{label}` — plain, a
/// `$param` query, and the filtered form — with the shared query value. One
/// fixture, so a fourth perturbation reaches every companion suite.
pub fn search_perturbations(label: &str) -> ([String; 3], Value) {
    let coords = format!("{COORDS:?}");
    let spellings = [
        plain_search(label, true),
        search_statement(label, "$q", "", true),
        search_statement(label, &coords, " WHERE n.grp = 1", true),
    ];
    let q = super::floats(&COORDS);
    (spellings, q)
}

/// The expected PROFILE count of an exact `Value`-sweep scan.
pub fn value_scan() -> relate::VectorScanCounters {
    relate::VectorScanCounters {
        value_scan: 1,
        ..Default::default()
    }
}

/// The expected PROFILE count of a companion-served scan.
pub fn companion_scan() -> relate::VectorScanCounters {
    relate::VectorScanCounters {
        companion: 1,
        ..Default::default()
    }
}

/// One cached-path differential step at walk `step`, window `k`: the
/// unfiltered and the filtered answer must equal the exact `Value` scan's,
/// for query `q` and filter value `g`. The one loop both cached-path suites
/// run; `step` names the write-walk iteration a failure came from.
pub fn assert_paths_agree(
    c: &mut relate::Connection,
    unfiltered: &str,
    filtered: &str,
    q: &Value,
    g: &Value,
    step: usize,
    k: i64,
) {
    let un = super::params(&[("q", q.clone()), ("k", Value::Int(k))]);
    assert_eq!(
        super::answer(c, unfiltered, &un),
        super::declined_answer(c, unfiltered, &un),
        "unfiltered step={step} k={k}"
    );
    let fi = super::params(&[("q", q.clone()), ("k", Value::Int(k)), ("g", g.clone())]);
    assert_eq!(
        super::answer(c, filtered, &fi),
        super::declined_answer(c, filtered, &fi),
        "filtered step={step} k={k}"
    );
}
