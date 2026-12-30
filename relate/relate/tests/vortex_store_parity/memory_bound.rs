//! The decoded-cache memory bound (ADR-1065 point 9): the store's five decode
//! caches share ONE byte budget charged as one resident total, a
//! `(part, group, kid)` is retained in one representation, and the ADR-1010
//! off switch restores the prior independent-cache behaviour with identical
//! answers.
//!
//! The headline measurement is [`store_on_retained_structure_stays_within_the_shared_budget`]:
//! over one 200000-node parquet-wide checkpoint it compares a store-on open's
//! retained structure with the store-off compact path (cold and hot), checks
//! the string group-by's decoded caches stay within the one shared budget, and
//! checks the statement's store working set is at most the compact promoted
//! bytes the store freed. It is `#[ignore]`d — it stages 200k nodes and a full
//! string group-by — and run explicitly.

use relate::{Database, OpenOptions};

use super::{exclusive, rows, seeded_store, store_on};

/// A varied seed: a string key with five values, an int key with nulls absent
/// on some rows, and a float key, so a group-by, a filter and a projection all
/// cross the store's typed and encoded paths.
const SEED: &str = "UNWIND range(0, 63) AS i \
     CREATE (:N {i: i % 7, s: 'v' + toString(i % 5), f: toFloat(i) / 8.0, b: i % 2 = 0})";

/// The probe statements a budget mode could in principle change: a string
/// group-by, an int group-by, a carried-column filter and a whole-row
/// projection.
const PROBES: [&str; 4] = [
    "MATCH (n:N) RETURN n.s AS s, count(*) AS c ORDER BY s",
    "MATCH (n:N) RETURN n.i AS i, count(*) AS c ORDER BY i",
    "MATCH (n:N) WHERE n.f > 2.0 RETURN count(*) AS c",
    "MATCH (n:N) RETURN id(n) AS id, n.s AS s, n.i AS i ORDER BY id(n)",
];

/// One probe's rendered rows.
type ProbeRows = Vec<Vec<String>>;

/// Every probe's rendered rows under the current budget mode.
fn probe_rows(db: &Database) -> Vec<ProbeRows> {
    let mut conn = db.connect().unwrap();
    PROBES
        .iter()
        .map(|statement| rows(&mut conn, statement))
        .collect()
}

/// Restore the shared-budget default when the test leaves, so a panic cannot
/// leak the off switch into a sibling test.
struct RestoreShared;

impl Drop for RestoreShared {
    fn drop(&mut self) {
        relate_executor::set_shared_decode_budget(true);
    }
}

/// The ADR-1010 off switch — each cache bounded by the whole limit, the prior
/// behaviour — answers every probe identically to the one shared budget, on a
/// fresh store either way so both modes decode cold.
#[test]
fn the_shared_budget_off_switch_answers_identically() {
    let _exclusive = exclusive();
    let _restore = RestoreShared;

    relate_executor::set_shared_decode_budget(true);
    let (_on_dir, on) =
        relate_executor::with_column_group_rows(8, || seeded_store(store_on(), SEED));
    assert!(on.vortex_parts() >= 1, "the shared-budget side has a store");
    let shared = probe_rows(&on);

    relate_executor::set_shared_decode_budget(false);
    let (_off_dir, off) =
        relate_executor::with_column_group_rows(8, || seeded_store(store_on(), SEED));
    assert!(
        off.vortex_parts() >= 1,
        "the independent-cache side has a store"
    );
    let independent = probe_rows(&off);

    assert_eq!(
        shared, independent,
        "the decoded-budget mode changed an answer"
    );
}

/// The memory-bound measurement over 200000 nodes `{key int, grp int, tag long
/// string}`: a store-on open's retained structure is at or below the store-off
/// compact path in both the cold and the hot state, the string group-by's
/// decoded caches stay within the one shared 8 MiB budget, and the statement's
/// store working set is at most the compact promoted bytes the store freed.
#[test]
#[ignore = "stages 200000 nodes and a full string group-by; run explicitly"]
fn store_on_retained_structure_stays_within_the_shared_budget() {
    use relate_core::value_to_cypher;
    use relate_model::wire::plan_node_wire;

    let _exclusive = exclusive();
    const N: usize = 200_000;
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    // One checkpoint, seeded store-off so the parquet-wide node part is the
    // shared source both reopens read.
    {
        let db = Database::open_with(&uri, OpenOptions::default()).unwrap();
        let mut conn = db.connect().unwrap();
        for start in (0..N).step_by(10_000) {
            let end = start + 10_000 - 1;
            conn.query(&format!(
                "UNWIND range({start}, {end}) AS i \
                 CREATE (:Item {{key: i, grp: i % 8, tag: 'tag-' + toString(i) + \
                 '-padding-padding-padding-padding-padding-padding-padding-padding'}})"
            ))
            .unwrap();
        }
        db.checkpoint().unwrap();
    }

    // Store-off: the compact records carry every promoted key.
    let off_bytes = {
        let off = Database::open_with(&uri, OpenOptions::default()).unwrap();
        assert_eq!(off.vortex_parts(), 0, "the store-off oracle has no source");
        off.retained_structure_bytes()
    };

    // Store-on cold: the compact residual plus the sealed compressed file, no
    // decoded group retained.
    let on = Database::open_with(&uri, store_on()).unwrap();
    assert!(on.vortex_parts() >= 1, "the loader attached the store");
    let on_cold = on.retained_structure_bytes();
    let (compressed_cold, decoded_cold) = on
        .vortex_store_structure_split()
        .expect("the store-on open carries a store");
    assert_eq!(decoded_cold, 0, "a cold store retains no decoded group");
    assert!(
        on_cold <= off_bytes,
        "store-on cold structure {on_cold} exceeds store-off {off_bytes}"
    );
    // The compact promoted bytes the store freed: the structure the store-off
    // open holds minus the compact residual, which is the store-on cold
    // structure less its compressed file.
    let freed = (off_bytes - on_cold) + compressed_cold;

    // Hot: the string group-by fills the decoded caches with the tag groups.
    let mut conn = on.connect().unwrap();
    let result = conn
        .query("PROFILE MATCH (n:Item) RETURN n.tag AS k, count(*) AS c")
        .unwrap();
    assert!(!result.rows.is_empty(), "the group-by answered rows");
    let root = result.plan_root().expect("PROFILE stamps a plan tree");
    let wire = value_to_cypher(&root.to_value());
    let working_set = u64::try_from(
        plan_node_wire(&wire)
            .statement_store_working_set_bytes
            .expect("the store-on statement charges a working set"),
    )
    .expect("the store working set is a non-negative byte count");

    let (_compressed_hot, decoded_hot) = on
        .vortex_store_structure_split()
        .expect("the store-on open carries a store");
    let budget = on
        .vortex_store_decode_budget()
        .expect("the store-on open carries a store");
    let on_hot = on.retained_structure_bytes();
    eprintln!(
        "memory-bound: store-off {off_bytes}; on-cold {on_cold} (compressed {compressed_cold}, \
         decoded {decoded_cold}); on-hot {on_hot} (decoded {decoded_hot}, budget {budget}); \
         freed compact {freed}; statement working set {working_set}"
    );
    assert!(
        decoded_hot <= budget,
        "the decoded caches summed {decoded_hot} bytes over the one {budget} byte shared budget"
    );
    assert!(
        on_hot <= off_bytes,
        "store-on hot structure {on_hot} exceeds store-off {off_bytes}"
    );
    assert!(
        working_set <= freed,
        "the statement's store working set {working_set} exceeds the freed compact bytes {freed}"
    );
}
