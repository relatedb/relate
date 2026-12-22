//! `relate import` point columns end-to-end (ADR-0972): the real binary reads
//! 2D and 3D points, a header default CRS and `point[]`, the imported values
//! feed a `POINT` index seek, `--graph-type` maps them, and `--on-error`
//! governs a bad point cell. Compiled with the `import` feature.
#![cfg(feature = "import")]

use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use crate::support;
use support::{json_of, query_count, query_rows, run_cli_in_home, tempdir};

const POINTS: &str = "id:ID(P),\"loc:point\",\"geo:point{crs:wgs-84}\",\"track:point[]\"\n\
    near,\"{x: 1.0, y: 1.0}\",\"{longitude: 12.5, latitude: 55.5}\",\"{x: 1, y: 1}; {x: 2, y: 2, z: 3}\"\n\
    far,\"{x: 9.0, y: 9.0, z: 4.0}\",\"{longitude: 1, latitude: 2, height: 3, crs: 'wgs-84-3d'}\",\n\
    none,,,\n";

/// Runs `relate import` over `body` into a fresh store; returns the store path,
/// the exit status and the raw stdout.
fn import(home: &Path, work: &Path, body: &str, extra: &[&str]) -> (PathBuf, ExitStatus, String) {
    let csv = work.join("p.csv");
    std::fs::write(&csv, body).unwrap();
    let db = work.join("store");
    let tag = format!("P={}", csv.display());
    let mut args = vec![
        "import",
        "-d",
        db.to_str().unwrap(),
        "--nodes",
        &tag,
        "--json",
    ];
    args.extend_from_slice(extra);
    let (status, stdout, _) = run_cli_in_home(&args, home);
    (db, status, stdout)
}

#[test]
fn point_columns_import_through_the_binary_and_a_point_index_seeks_them() {
    let home = tempdir();
    let work = tempdir();
    let (db, status, stdout) = import(home.path(), work.path(), POINTS, &[]);
    assert!(status.success(), "import failed: {stdout}");
    let report = json_of(&stdout);
    assert_eq!(report["nodes"], 3);
    assert_eq!(report["rejected"]["total"], 0);

    let (home, db) = (home.path(), db.as_path());
    // 2D cartesian 7203, 3D cartesian 9157; the header default wgs-84 (4326)
    // and the cell's own wgs-84-3d (4979).
    let rows = query_rows(
        home,
        db,
        &[],
        "MATCH (p:P) WHERE p.loc IS NOT NULL \
         RETURN p.id AS id, p.loc.srid AS loc, p.geo.srid AS geo ORDER BY id",
    );
    assert_eq!(
        rows,
        vec![
            serde_json::json!({"id": "far", "loc": 9157, "geo": 4979}),
            serde_json::json!({"id": "near", "loc": 7203, "geo": 4326}),
        ]
    );
    let track = query_rows(
        home,
        db,
        &[],
        "MATCH (p:P {id: 'near'}) RETURN size(p.track) AS n, p.track[1].srid AS srid",
    );
    assert_eq!(track, vec![serde_json::json!({"n": 2, "srid": 9157})]);

    let (status, _, stderr) = run_cli_in_home(
        &[
            "-d",
            db.to_str().unwrap(),
            "CREATE POINT INDEX locIndex FOR (n:P) ON (n.loc)",
        ],
        home,
    );
    assert!(status.success(), "{stderr}");
    let seek = query_rows(
        home,
        db,
        &[],
        "MATCH (n:P) WHERE point.withinBBox(n.loc, point({x: 0, y: 0}), point({x: 2, y: 2})) \
         RETURN n.id AS id",
    );
    assert_eq!(seek, vec![serde_json::json!({"id": "near"})]);
}

#[test]
fn graph_type_maps_point_columns() {
    let home = tempdir();
    let work = tempdir();
    let (db, status, stdout) = import(home.path(), work.path(), POINTS, &["--graph-type"]);
    assert!(status.success(), "import failed: {stdout}");
    let report = json_of(&stdout);
    let spec = report["graph_type"].as_str().expect("the installed type");
    assert!(spec.contains("`loc` :: POINT"), "{spec}");
    assert!(spec.contains("`geo` :: POINT"), "{spec}");
    assert!(spec.contains("`track` :: LIST<POINT NOT NULL>"), "{spec}");
    let (status, shown, stderr) = run_cli_in_home(
        &["-d", db.to_str().unwrap(), "SHOW CURRENT GRAPH TYPE"],
        home.path(),
    );
    assert!(status.success(), "{stderr}");
    assert!(shown.contains("POINT"), "got: {shown}");
}

#[test]
fn a_bad_point_cell_exits_6_or_is_skipped() {
    let home = tempdir();
    let work = tempdir();
    let body = "id:ID(P),\"loc:point{crs:wgs-84}\"\n\
        1,\"{longitude: 1, latitude: 2}\"\n\
        2,\"{longitude: 1, latitude: 91}\"\n\
        3,POINT(1 2)\n";
    let (db, status, stdout) = import(home.path(), work.path(), body, &[]);
    assert_eq!(status.code(), Some(6), "got: {stdout}");
    assert!(
        stdout.contains("\"code\":\"validation_error\"") && stdout.contains("p.csv:3"),
        "got: {stdout}"
    );
    assert!(stdout.contains("column 'loc'"), "got: {stdout}");
    assert!(!db.exists(), "no store on failure");

    let (db, status, stdout) = import(home.path(), work.path(), body, &["--on-error", "skip"]);
    assert!(status.success(), "skip must succeed: {stdout}");
    let report = json_of(&stdout);
    assert_eq!(report["nodes"], 1);
    assert_eq!(report["rejected"]["total"], 2);
    assert_eq!(
        query_count(home.path(), &db, &[], "MATCH (p:P) RETURN count(p) AS n"),
        1
    );
}
