//! Import load test with point columns (ADR-0972): `relate import` over
//! generated CSVs, a float-column baseline against 2D, 3D and `point[]`
//! columns. See [`relate_datasets::import_points`].

use std::path::PathBuf;

use clap::Parser;
use relate_datasets::import_points::{run_import_points, ImportPointsConfig, Shape};

#[derive(Parser, Debug)]
#[command(
    name = "import-point-loadtest",
    about = "relate import throughput with point columns against a float-column baseline"
)]
struct Args {
    /// Rows per generated CSV
    #[arg(long, default_value_t = 200_000)]
    rows: u64,
    /// Shapes to measure, comma-separated (`scalar`, `point`)
    #[arg(long, value_name = "LIST", value_delimiter = ',', value_parser = Shape::parse, default_values_t = Shape::ALL)]
    shapes: Vec<Shape>,
    /// Measured repetitions per shape; each re-generates its CSV and store, untimed
    #[arg(long, default_value_t = 1)]
    reps: usize,
    /// Directory for the generated CSVs and imported stores
    #[arg(long, default_value = "target/import-point-loadtest-data")]
    dir: PathBuf,
    /// Report JSON path
    #[arg(long, default_value = "target/import-point-loadtest.json")]
    out: PathBuf,
}

fn main() {
    let args = Args::parse();
    let cfg = ImportPointsConfig {
        dir: args.dir,
        rows: args.rows,
        shapes: args.shapes,
        reps: args.reps,
    };
    let report = match run_import_points(&cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    println!(
        "{:<8} {:>4} {:>9} {:>8} {:>12}",
        "shape", "rep", "rows", "ms", "rows/s"
    );
    for e in &report.results {
        println!(
            "{:<8} {:>4} {:>9} {:>8} {:>12.1}{}",
            e.shape.id(),
            e.rep,
            e.rows,
            e.duration_ms,
            e.rows_per_sec,
            e.error
                .as_deref()
                .map(|m| format!("  FAILED: {m}"))
                .unwrap_or_default()
        );
    }
    if let Err(e) = relate_datasets::report::write_report(&args.out, &report) {
        eprintln!("{e}");
        std::process::exit(1);
    }
    println!("wrote {}", args.out.display());
    let failed = report.results.iter().filter(|e| e.error.is_some()).count();
    if failed > 0 {
        eprintln!("{failed} measurement(s) failed the answer audit");
        std::process::exit(1);
    }
}
