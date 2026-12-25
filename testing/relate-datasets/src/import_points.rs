//! Import load test with point columns: `relate import` over generated CSVs,
//! timed per shape (ADR-0972).
//!
//! Loading is the subject, so the run goes through the import path
//! ([`relate_import::run`]), not Cypher `CREATE`. Two shapes carry the same
//! row count: `scalar` (the coordinates as plain float columns, the parse-cost
//! floor) and `point` (a 2D point, a 3D point with a header default CRS, and a
//! two-element `point[]` per row). After each timed import the store is
//! reopened and audited outside the timed region (ADR-1010): the node count
//! and the number of stored points must match what the generator wrote.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use relate::Database;
use relate_import::{parse_group, run, OnError, Options};
use serde::Serialize;

/// The measured shapes, in report order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Shape {
    Scalar,
    Point,
}

impl std::fmt::Display for Shape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

/// Points stored per `point`-shape row: `loc`, `geo` and the two `track` elements.
const POINTS_PER_POINT_ROW: u64 = 4;

impl Shape {
    pub const ALL: [Shape; 2] = [Shape::Scalar, Shape::Point];

    pub fn parse(s: &str) -> Result<Shape, String> {
        let name = s.trim().to_ascii_lowercase();
        Shape::ALL
            .iter()
            .copied()
            .find(|shape| shape.id() == name)
            .ok_or_else(|| {
                let names: Vec<&str> = Shape::ALL.iter().map(|shape| shape.id()).collect();
                format!("unknown shape '{s}' (expected {})", names.join("|"))
            })
    }

    pub fn id(self) -> &'static str {
        match self {
            Shape::Scalar => "scalar",
            Shape::Point => "point",
        }
    }
}

/// Writes `rows` rows of `shape` to `path`; coordinates are a pure function
/// of the row index so the audit needs no stored state.
fn write_csv(path: &Path, shape: Shape, rows: u64) -> std::io::Result<()> {
    let mut out = BufWriter::new(File::create(path)?);
    match shape {
        Shape::Scalar => writeln!(out, "id:ID(P),x:float,y:float,lon:float,lat:float,h:float")?,
        Shape::Point => writeln!(
            out,
            "id:ID(P),\"loc:point\",\"geo:point{{crs:wgs-84-3d}}\",\"track:point[]\""
        )?,
    }
    for i in 0..rows {
        let (x, y) = ((i % 1000) as f64 + 0.5, (i / 1000 % 1000) as f64 + 0.5);
        let (lon, lat) = ((i % 360) as f64 - 179.5, (i % 170) as f64 - 84.5);
        match shape {
            Shape::Scalar => writeln!(out, "{i},{x},{y},{lon},{lat},{}", i % 100)?,
            Shape::Point => writeln!(
                out,
                "{i},\"{{x: {x}, y: {y}}}\",\"{{longitude: {lon}, latitude: {lat}, height: {}}}\",\"{{x: {x}, y: {y}}}; {{x: {y}, y: {x}, z: 1}}\"",
                i % 100
            )?,
        }
    }
    out.flush()
}

#[derive(Debug, Clone)]
pub struct ImportPointsConfig {
    pub dir: PathBuf,
    pub rows: u64,
    pub shapes: Vec<Shape>,
    pub reps: usize,
}

impl ImportPointsConfig {
    /// Refuses a configuration that measures nothing, like `BulkConfig`.
    fn validate(&self) -> Result<(), String> {
        if self.shapes.is_empty() {
            return Err("import-point config: no shapes selected".into());
        }
        if self.rows == 0 {
            return Err("import-point config: --rows must be >= 1".into());
        }
        if self.reps == 0 {
            return Err("import-point config: --reps must be >= 1".into());
        }
        Ok(())
    }
}

/// The store directory of one (shape, rep) measurement under `dir`.
fn store_dir(dir: &Path, shape: Shape, rep: usize) -> PathBuf {
    dir.join(format!("{}-{rep}-store", shape.id()))
}

#[derive(Debug, Serialize)]
pub struct ImportPointsEntry {
    pub shape: Shape,
    pub rows: u64,
    pub rep: usize,
    pub duration_ms: u64,
    pub rows_per_sec: f64,
    pub peak_rss_bytes: Option<u64>,
    /// The answer audit's failure, if any (ADR-1010).
    pub error: Option<String>,
}

/// The report's `schema_version`; bump when a field is renamed or removed.
pub const IMPORT_POINTS_REPORT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
pub struct ImportPointsReport {
    pub schema_version: u32,
    pub results: Vec<ImportPointsEntry>,
}

fn audit(store: &str, shape: Shape, rows: u64) -> Result<(), String> {
    let db = Database::open(store).map_err(|e| e.to_string())?;
    let mut c = db.connect().map_err(|e| e.to_string())?;
    let nodes =
        crate::harness::scalar(&mut c, "MATCH (n:P) RETURN count(n)").map_err(|e| e.to_string())?;
    if nodes as u64 != rows {
        return Err(format!("import audit: {nodes} nodes, expected {rows}"));
    }
    if shape == Shape::Point {
        let points = crate::harness::scalar(
            &mut c,
            "MATCH (n:P) RETURN sum(CASE WHEN n.loc IS NULL THEN 0 ELSE 1 END \
             + CASE WHEN n.geo IS NULL THEN 0 ELSE 1 END + size(n.track))",
        )
        .map_err(|e| e.to_string())?;
        let want = (rows * POINTS_PER_POINT_ROW) as i64;
        if points != want {
            return Err(format!("import audit: {points} points, expected {want}"));
        }
    }
    Ok(())
}

/// Runs every (shape, rep): generate untimed, import timed, audit untimed.
pub fn run_import_points(cfg: &ImportPointsConfig) -> Result<ImportPointsReport, String> {
    cfg.validate()?;
    std::fs::create_dir_all(&cfg.dir).map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    for &shape in &cfg.shapes {
        for rep in 0..cfg.reps {
            let csv = cfg.dir.join(format!("{}.csv", shape.id()));
            let store = store_dir(&cfg.dir, shape, rep)
                .into_os_string()
                .into_string()
                .map_err(|p| format!("non-UTF-8 store path {p:?}"))?;
            relate_storage::reset_uri(&store, None).map_err(|e| e.to_string())?;
            write_csv(&csv, shape, cfg.rows).map_err(|e| e.to_string())?;
            let group = parse_group(&format!("P={}", csv.display())).map_err(|e| e.to_string())?;
            let options = Options {
                database: store.clone(),
                nodes: vec![group],
                relationships: Vec::new(),
                on_error: OnError::Fail,
                check: false,
                progress: false,
                null: None,
                graph_type: false,
                id_type: None,
            };
            let start = Instant::now();
            let report = run(&options).map_err(|e| e.to_string())?;
            let elapsed = start.elapsed();
            let secs = elapsed.as_secs_f64();
            let ms = elapsed.as_millis() as u64;
            results.push(ImportPointsEntry {
                shape,
                rows: cfg.rows,
                rep,
                duration_ms: ms,
                rows_per_sec: if secs > 0.0 {
                    cfg.rows as f64 / secs
                } else {
                    0.0
                },
                peak_rss_bytes: report.peak_rss_bytes,
                error: audit(&store, shape, cfg.rows).err(),
            });
        }
    }
    Ok(ImportPointsReport {
        schema_version: IMPORT_POINTS_REPORT_SCHEMA_VERSION,
        results,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_shapes_import_and_pass_the_audit() {
        let dir = tempfile::tempdir().unwrap();
        let report = run_import_points(&ImportPointsConfig {
            dir: dir.path().to_path_buf(),
            rows: 50,
            shapes: Shape::ALL.to_vec(),
            reps: 1,
        })
        .unwrap();
        assert_eq!(report.results.len(), 2);
        for e in &report.results {
            assert_eq!(e.error, None, "{:?}", e.shape);
        }
    }

    #[test]
    fn the_audit_rejects_a_wrong_row_count() {
        let dir = tempfile::tempdir().unwrap();
        run_import_points(&ImportPointsConfig {
            dir: dir.path().to_path_buf(),
            rows: 10,
            shapes: vec![Shape::Point],
            reps: 1,
        })
        .unwrap();
        let err = audit(
            store_dir(dir.path(), Shape::Point, 0).to_str().unwrap(),
            Shape::Point,
            11,
        )
        .unwrap_err();
        assert!(err.contains("10 nodes, expected 11"), "{err}");
    }

    #[test]
    fn an_empty_configuration_is_refused() {
        let cfg = ImportPointsConfig {
            dir: PathBuf::from("unused"),
            rows: 10,
            shapes: Vec::new(),
            reps: 1,
        };
        assert!(run_import_points(&cfg).unwrap_err().contains("no shapes"));
    }

    #[test]
    fn an_unknown_shape_is_refused() {
        assert!(Shape::parse("polygon").is_err());
    }
}
