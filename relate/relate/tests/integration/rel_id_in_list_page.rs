//! #2585: a small `id(r)`/`elementId(r)` `IN` list paged in `id(r)` order
//! must probe the named relationships (in `id(r)` order) instead of walking
//! the whole relationship `IdVec`. Before, `WHERE id(r) IN [4095, 4091] …
//! ORDER BY id(r) LIMIT 2` on a 4,096-relationship store cost 4,096 db hits
//! for two rows; the probe reads only the listed relationships.
//!
//! The probe is the ordered relationship scan's `Probe` mode: it collects
//! the distinct ids the `IN`/`=` seek names (dropping a null member, deduping,
//! declining the whole seek on a non-null unreadable member — the
//! `in_list_ids` policy), keeps them only while the set fits
//! `REL_ID_SCAN_CHUNK`, then visits them in `id(r)` order through the same
//! visibility / type / direction / endpoint / residual admission the walk
//! runs before the paging sink. The residual re-evaluates the predicate, so
//! the probe narrows the search, never the answer.
//!
//! The general walking path is the differential oracle: `id(r) = A OR id(r)
//! = B` is the same answer as `id(r) IN [A, B]` but is not an id-set
//! conjunct, so it keeps the full ordered walk — every probe spelling is
//! compared against it row for row.
//!
//! `PROFILE` narrates the seek and the walk under the same operator, so the
//! store work (`db_hits`) is the probe: a probed page reads the listed
//! relationships, a walked page reads the span.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{plan, tree_metric};
use common::rows::{column_ints, first_column_ints, run, run_with_params};
use relate::Value;

/// A hub `(:A)` with `rels` `[:R {k: i}]`→`(:N)` relationships. Relationship
/// `k` gets a verified id so the probes name real ids rather than assuming
/// insertion order.
fn hub(rels: i64) -> relate::Connection {
    let mut c = connection();
    run(
        &mut c,
        &format!(
            "CREATE (a:A) WITH a UNWIND range(1, {rels}) AS i \
             CREATE (a)-[:R {{k:i}}]->(:N {{i:i, k:i % 16}})"
        ),
    );
    c
}

/// The id of the relationship carrying `k`, fetched by property.
fn rid_of(c: &mut relate::Connection, k: i64) -> i64 {
    let ids = column_ints(
        c,
        &format!("MATCH ()-[r:R]->() WHERE r.k = {k} RETURN id(r)"),
    );
    assert_eq!(ids.len(), 1, "relationship k={k} is unique");
    ids[0]
}

/// The `db_hits` a `PROFILE`d statement reported.
fn db_hits(c: &mut relate::Connection, query: &str) -> u64 {
    tree_metric(plan(&run(c, &format!("PROFILE {query}"))), |m| m.db_hits)
}

/// The one-column answer of a statement, read back through `PROFILE`.
fn answer(c: &mut relate::Connection, query: &str) -> Vec<i64> {
    first_column_ints(&run(c, &format!("PROFILE {query}")))
}

/// The `db_hits` an `IN` list page costs — the probe budget. A probed page
/// reads only its listed relationships plus the endpoint nodes it binds, so
/// it is independent of the store span; a walked page reads the whole span.
/// The bound stays far below the 4,096-rel fixture so it cannot pass a walk.
const PROBE_HITS: u64 = 16;

#[test]
fn small_id_list_probes_in_id_order_instead_of_walking() {
    let mut c = hub(4_096);
    let hi = rid_of(&mut c, 4_096); // newest rel
    let lo = rid_of(&mut c, 4_092); // four ids earlier

    // Base: a duplicate member, deduped; the page is the two ids in order.
    let base = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{hi}, {lo}, {hi}] RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    let hits = db_hits(&mut c, &base);
    assert_eq!(answer(&mut c, &base), vec![lo, hi], "base answer");
    assert!(
        hits <= PROBE_HITS,
        "the IN list must probe, not walk 4,096 rels: {hits} db_hits (want <= {PROBE_HITS})"
    );

    // Differential oracle: the OR spelling is the same answer, but it is not
    // an id-set conjunct, so it keeps the general ordered walk.
    let oracle = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) = {hi} OR id(r) = {lo} RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    assert_eq!(
        first_column_ints(&run(&mut c, &format!("PROFILE {oracle}"))),
        vec![lo, hi],
        "the general path answers the same rows"
    );

    // A redundant lower bound (issue query 2) narrows the list, never re-walks.
    let bounded = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) >= {lo} AND id(r) IN [{hi}, {lo}, {hi}] RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    assert_eq!(answer(&mut c, &bounded), vec![lo, hi], "bounded answer");
    assert!(
        db_hits(&mut c, &bounded) <= PROBE_HITS,
        "a redundant range bound must keep the probe"
    );

    // Widely separated ids (issue query 3): narrowing the interval would not
    // help, so the probe must visit the two ids directly.
    let first = rid_of(&mut c, 1);
    let wide = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{first}, {hi}] RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    assert_eq!(
        answer(&mut c, &wide),
        vec![first, hi],
        "widely separated answer"
    );
    assert!(
        db_hits(&mut c, &wide) <= PROBE_HITS,
        "widely separated ids must probe, not walk the interval"
    );
}

#[test]
fn probe_page_honours_direction_skip_and_limit() {
    let mut c = hub(4_096);
    let ids: Vec<i64> = [1_i64, 2, 3, 4, 5]
        .into_iter()
        .map(|k| rid_of(&mut c, k))
        .collect();
    let list = ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");

    // ASC and DESC page orders.
    let asc = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{list}] RETURN id(r) AS x ORDER BY id(r) ASC LIMIT 2"
    );
    let desc = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{list}] RETURN id(r) AS x ORDER BY id(r) DESC LIMIT 2"
    );
    assert_eq!(answer(&mut c, &asc), vec![ids[0], ids[1]]);
    assert_eq!(answer(&mut c, &desc), vec![ids[4], ids[3]]);
    assert!(db_hits(&mut c, &asc) <= PROBE_HITS);
    assert!(db_hits(&mut c, &desc) <= PROBE_HITS);

    // SKIP/LIMIT inside the ordered list.
    let skip = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{list}] RETURN id(r) AS x ORDER BY id(r) ASC SKIP 1 LIMIT 2"
    );
    assert_eq!(
        answer(&mut c, &skip),
        vec![ids[1], ids[2]],
        "SKIP 1 LIMIT 2"
    );

    // SKIP past the list answers nothing, reading only the listed ids.
    let past = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{list}] RETURN id(r) AS x ORDER BY id(r) ASC SKIP 9 LIMIT 2"
    );
    assert!(answer(&mut c, &past).is_empty(), "SKIP past the list");
}

#[test]
fn probe_spellings_answer_the_same_rows() {
    let mut c = hub(4_096);
    let hi = rid_of(&mut c, 4_096);
    let lo = rid_of(&mut c, 4_092);
    let base = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{hi}, {lo}] RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    let want = answer(&mut c, &base);

    // $param list.
    let param = run_with_params(
        &mut c,
        "PROFILE MATCH (a)-[r:R]->(n) WHERE id(r) IN $ids RETURN id(r) AS x ORDER BY id(r) LIMIT 2",
        BTreeMap::from([(
            "ids".to_string(),
            Value::List(vec![Value::Int(hi), Value::Int(lo)].into()),
        )]),
    );
    assert_eq!(first_column_ints(&param), want, "$param list");

    // Reversed direction spelling.
    let reversed = format!(
        "MATCH (n)<-[r:R]-(a) WHERE id(r) IN [{hi}, {lo}] RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    assert_eq!(answer(&mut c, &reversed), want, "reversed direction");

    // elementId() form.
    let eid_hi = run(
        &mut c,
        &format!("MATCH ()-[r:R]->() WHERE id(r) = {hi} RETURN elementId(r)"),
    )
    .rows[0][0]
        .clone();
    let eid_lo = run(
        &mut c,
        &format!("MATCH ()-[r:R]->() WHERE id(r) = {lo} RETURN elementId(r)"),
    )
    .rows[0][0]
        .clone();
    let element = run_with_params(
        &mut c,
        "PROFILE MATCH (a)-[r:R]->(n) WHERE elementId(r) IN $eids RETURN id(r) AS x ORDER BY id(r) LIMIT 2",
        BTreeMap::from([("eids".to_string(), Value::List(vec![eid_hi, eid_lo].into()))]),
    );
    assert_eq!(first_column_ints(&element), want, "elementId form");

    // The inline rel-WHERE spelling is a separate path that keeps its walk;
    // it must still answer the same rows.
    let inline = format!(
        "MATCH (a)-[r:R WHERE id(r) IN [{hi}, {lo}]]->(n) RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    assert_eq!(answer(&mut c, &inline), want, "inline rel WHERE");
}

#[test]
fn null_duplicate_missing_and_deleted_members_stay_correct() {
    let mut c = hub(4_096);
    let hi = rid_of(&mut c, 4_096);
    let lo = rid_of(&mut c, 4_092);
    let want = vec![lo, hi];

    // Null member dropped, duplicate deduped.
    let null_dup = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{hi}, null, {lo}, {lo}] RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    assert_eq!(answer(&mut c, &null_dup), want, "null + duplicate");
    assert!(
        db_hits(&mut c, &null_dup) <= PROBE_HITS,
        "null keeps the probe"
    );

    // A missing (never created) id is skipped, the rest probed.
    let missing = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [999999, {hi}, {lo}] RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    assert_eq!(answer(&mut c, &missing), want, "missing id skipped");

    // A deleted id is skipped, the rest probed.
    let gone = rid_of(&mut c, 3);
    run(
        &mut c,
        &format!("MATCH ()-[r:R]->() WHERE id(r) = {gone} DELETE r"),
    );
    let deleted = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{gone}, {hi}, {lo}] RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    assert_eq!(answer(&mut c, &deleted), want, "deleted id skipped");
    // The oracle agrees the deleted id is gone.
    let deleted_oracle = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) = {gone} OR id(r) = {hi} OR id(r) = {lo} RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    assert_eq!(answer(&mut c, &deleted_oracle), want, "deleted id: oracle");

    // A non-null unreadable member declines the seek; the walk still answers.
    let unreadable = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{hi}, 'not-an-id'] RETURN id(r) AS x ORDER BY id(r) LIMIT 5"
    );
    assert_eq!(
        answer(&mut c, &unreadable),
        vec![hi],
        "unreadable declines to the walk"
    );
}

#[test]
fn self_loop_id_in_list_probes_and_answers_once() {
    let mut c = hub(64);
    run(&mut c, "MATCH (a:A) CREATE (a)-[:R {k: 9999}]->(a)");
    let loop_rid = rid_of(&mut c, 9_999);

    // A self-loop matched undirected must emit once, whatever the list holds.
    let q = format!(
        "MATCH (a)-[r:R]-(b) WHERE id(r) IN [{loop_rid}] RETURN id(r) AS x ORDER BY id(r) LIMIT 5"
    );
    assert_eq!(answer(&mut c, &q), vec![loop_rid], "self-loop emits once");
    assert!(db_hits(&mut c, &q) <= PROBE_HITS, "self-loop probes");
}

#[test]
fn a_list_larger_than_the_chunk_cap_keeps_the_walk() {
    // More distinct ids than the probe cap: the ordered walk serves it (and
    // early-stops on the page), answering still exactly.
    let mut c = hub(512);
    let ids: Vec<i64> = (1..=100).map(|k| rid_of(&mut c, k)).collect();
    let list = ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let q = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{list}] RETURN id(r) AS x ORDER BY id(r) ASC LIMIT 2"
    );
    assert_eq!(
        answer(&mut c, &q),
        vec![ids[0], ids[1]],
        "walk answers the page"
    );
}

#[test]
fn probe_hits_are_independent_of_store_span() {
    // Same probe over a small and a large store costs the same db hits — the
    // probe never reads the span.
    let mut small = hub(128);
    let mut large = hub(4_096);
    let s_hi = rid_of(&mut small, 128);
    let s_lo = rid_of(&mut small, 124);
    let l_hi = rid_of(&mut large, 4_096);
    let l_lo = rid_of(&mut large, 4_092);
    let sq = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{s_hi}, {s_lo}] RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    let lq = format!(
        "MATCH (a)-[r:R]->(n) WHERE id(r) IN [{l_hi}, {l_lo}] RETURN id(r) AS x ORDER BY id(r) LIMIT 2"
    );
    assert_eq!(
        db_hits(&mut small, &sq),
        db_hits(&mut large, &lq),
        "size independent"
    );
    assert!(db_hits(&mut large, &lq) <= PROBE_HITS);
}
