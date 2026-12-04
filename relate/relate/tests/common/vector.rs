//! The vector-SEARCH fixture family: the spelling perturbations one search
//! is asserted under (plain, a `$param` query, the filtered form), the shared
//! query value, and the cached-path differential step. A statement fixture,
//! not a plan probe — `common::plan` owns the plan-tree readers.

use relate::Value;

/// The query coordinates, held once: the same numbers build the bound
/// parameter and the inline Cypher list, so the spellings cannot drift.
const COORDS: [f64; 4] = [1.0, 0.5, 0.0, 0.25];

/// The three spellings of one vector search over `idx_{label}` — plain, a
/// `$param` query, and the filtered form — with the shared query value. One
/// fixture, so a fourth perturbation reaches every companion suite.
pub fn search_perturbations(label: &str) -> ([String; 3], Value) {
    let coords = format!("{COORDS:?}");
    let spellings = [
        format!(
            "PROFILE MATCH (n:{label}) SEARCH n IN (VECTOR INDEX idx_{label} \
             FOR {coords} LIMIT 5) SCORE AS s RETURN n.id AS id, s"
        ),
        format!(
            "PROFILE MATCH (n:{label}) SEARCH n IN (VECTOR INDEX idx_{label} \
             FOR $q LIMIT 5) SCORE AS s RETURN n.id AS id, s"
        ),
        format!(
            "PROFILE MATCH (n:{label}) SEARCH n IN (VECTOR INDEX idx_{label} \
             FOR {coords} WHERE n.grp = 1 LIMIT 5) \
             SCORE AS s RETURN n.id AS id, s"
        ),
    ];
    let q = super::floats(&COORDS);
    (spellings, q)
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
