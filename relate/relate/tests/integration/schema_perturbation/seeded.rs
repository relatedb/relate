//! A checked-in seeded read defect for the schema perturbation gate: the
//! store is corrupted behind the oracle's back after `build`, and the gate's
//! own `verify_world` must go red.
//!
//! The symptom is the one a removed storage payload once produced: a
//! property the oracle wrote reads back as something else (null, or absent).
//! The corruption goes through Cypher (`SET e = {}`, `REMOVE`, a mistyped
//! `SET`), so no engine source is touched. The original proof, a throwaway
//! tree with `Payload::Triple` restored, was recorded once; this one keeps
//! the symptom reproducible in every run.
//!
//! These tests drive `build` and `verify_world` directly, never `run_seed`,
//! so the `SeedOnFailure` replay line (which prints on any panic, caught or
//! not) is never armed here and a green run prints no replay hint.

use std::panic::{catch_unwind, AssertUnwindSafe};

use super::*;

const SEEDS: [(u64, &str); 3] = [(0x9, "both"), (0x4, "nodes only"), (0x1, "rels only")];

/// The panic text of `verify_world`, or `None` when it passes.
fn red(conn: &mut Connection, world: &World, seed: u64) -> Option<String> {
    let err = catch_unwind(AssertUnwindSafe(|| verify_world(conn, world, seed))).err()?;
    Some(
        err.downcast_ref::<String>()
            .cloned()
            .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
            .expect("the gate panics with a text message"),
    )
}

fn expect_red(conn: &mut Connection, world: &World, seed: u64, what: &str, kind: &str) -> String {
    let msg = red(conn, world, seed)
        .unwrap_or_else(|| panic!("seed {seed:#x}: the gate stayed green under: {what}"));
    assert!(
        msg.contains(&format!("{kind} ")) && msg.contains("mismatch"),
        "seed {seed:#x}: `{what}` went red with an unexpected message: {msg}"
    );
    msg
}

fn run(conn: &mut Connection, q: &str) {
    conn.query(q).unwrap();
}

/// Builds the seed's world, then checks the control and every seeded defect.
fn prove(seed: u64) {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("csv");
    std::fs::create_dir(&csv).unwrap();
    let path = dir.path().join("db").to_str().unwrap().to_string();
    let db = Database::open_with(
        &path,
        OpenOptions {
            load_csv_dir: Some(csv.clone()),
            mode: OpenMode::Writable,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let mut conn = db.connect().unwrap();
    let world = build(&mut conn, seed, &csv);

    // Control: the untouched world is green.
    assert_eq!(
        red(&mut conn, &world, seed),
        None,
        "control, seed {seed:#x}"
    );

    // Milder defects on one entity: a dropped property, then a mistyped one.
    // Each goes red, is repaired from the oracle, and the world is green again.
    let (kind, victim) = match world.nodes.iter().find(|e| !e.props.is_empty()) {
        Some(e) => (EntityKind::Node, e),
        None => (
            EntityKind::Rel,
            world
                .rels
                .iter()
                .find(|e| !e.props.is_empty())
                .expect("every seed writes some entity with properties"),
        ),
    };
    let (key, value) = victim.props.iter().next().unwrap();
    let at = format!(
        "MATCH {} WHERE elementId(e) = '{}'",
        kind.pattern(),
        victim.eid
    );
    let restore = |conn: &mut Connection| {
        conn.query_with_params(
            &format!("{at} SET e.{} = $v", quoted(key)),
            BTreeMap::from([("v".to_string(), value.clone())]),
        )
        .unwrap();
    };
    run(&mut conn, &format!("{at} REMOVE e.{}", quoted(key)));
    expect_red(&mut conn, &world, seed, "one dropped property", kind.name());
    restore(&mut conn);
    assert_eq!(red(&mut conn, &world, seed), None, "repair, seed {seed:#x}");
    run(
        &mut conn,
        &format!("{at} SET e.{} = 'mistyped'", quoted(key)),
    );
    expect_red(
        &mut conn,
        &world,
        seed,
        "one mistyped property",
        kind.name(),
    );
    restore(&mut conn);
    assert_eq!(red(&mut conn, &world, seed), None, "repair, seed {seed:#x}");

    // Wholesale: every property reads back empty. Relationships first, so the
    // red names them (nodes are verified before relationships).
    if world.rels.iter().any(|e| !e.props.is_empty()) {
        run(&mut conn, "MATCH ()-[r]->() SET r = {}");
        expect_red(&mut conn, &world, seed, "every rel property nulled", "rel");
    }
    if world.nodes.iter().any(|e| !e.props.is_empty()) {
        run(&mut conn, "MATCH (n) SET n = {}");
        let msg = expect_red(
            &mut conn,
            &world,
            seed,
            "every node property nulled",
            "node",
        );
        eprintln!("seed {seed:#x} red: {msg}");
    }
}

#[test]
fn seeded_read_defect_goes_red_for_the_both_placement_seed() {
    prove(SEEDS[0].0);
}

#[test]
fn seeded_read_defect_goes_red_for_the_nodes_only_seed() {
    prove(SEEDS[1].0);
}

#[test]
fn seeded_read_defect_goes_red_for_the_rels_only_seed() {
    prove(SEEDS[2].0);
}

#[test]
fn the_seeded_defect_seeds_are_the_per_pr_seeds() {
    let ours: Vec<u64> = SEEDS.iter().map(|(s, _)| *s).collect();
    assert_eq!(ours, PER_PR_SEEDS.to_vec());
}
