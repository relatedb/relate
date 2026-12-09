//! REL8-2700 / ADR-0850: repeated MATCH/DELETE/CREATE of one node's
//! single relationship keeps a stable per-run cost — the commit reclaims
//! the deletes no pinned snapshot can still see, and the sealed
//! tombstones are id-keyed, so neither the delta chunk nor the tombstone
//! column accumulates the loop's history (AoC finding 3.2: four
//! consecutive 2,000-cycle runs grew 0.07 → 0.16 → 0.26 → 0.36 s).
//!
//! The wall-clock oracle is the ticket's own invariant (cost stability),
//! deliberately generous at 2× — the broken shape grows ~7× here; the
//! structural fact (no residue) is pinned beside the reclaim in
//! `graph/tests/reclaim.rs`.

use std::time::Instant;

use crate::common;

#[test]
fn rel8_2700_relink_delete_cost_stays_flat() {
    let mut conn = common::fixtures::connection();
    conn.query("CREATE (k:K)-[:AT]->(:P)").unwrap();

    let mut first = None;
    let mut last = None;
    for run in 0..4 {
        let start = Instant::now();
        // Every run actually relinks 2,000 times — stated, not assumed.
        let relinked = common::rows::column_ints(
            &mut conn,
            "UNWIND range(1, 2000) AS i CALL (i) { \
               MATCH (k:K)-[r:AT]->(p) DELETE r CREATE (k)-[:AT]->(p) \
             } RETURN count(*)",
        );
        assert_eq!(relinked, vec![2000], "run {run} relinked every cycle");
        let elapsed = start.elapsed();
        eprintln!("run {run}: {elapsed:.2?}");
        first.get_or_insert(elapsed);
        last = Some(elapsed);
    }
    // The read the loop's MATCH runs stays fast after the deletes
    // (the report's probe shape).
    let read_start = Instant::now();
    let read = common::rows::column_ints(
        &mut conn,
        "UNWIND range(1, 2000) AS i CALL (i) { \
           MATCH (k:K)-[r:AT]->(p) RETURN p \
         } RETURN count(*)",
    );
    assert_eq!(read, vec![2000]);
    eprintln!("read probe: {:.2?}", read_start.elapsed());

    let first = first.unwrap().as_secs_f64();
    let last = last.unwrap().as_secs_f64();
    eprintln!(
        "first {first:.3}s last {last:.3}s ratio {:.2}",
        last / first
    );
    assert!(
        last < first * 2.0,
        "deletion cost grew {first:.3}s -> {last:.3}s across runs"
    );
}
