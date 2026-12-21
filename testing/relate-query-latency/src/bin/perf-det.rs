//! `perf-det`: the exact work counts of the 30-query suite (ADR-0992) —
//! allocations, bytes and `db_hits` of one execution per query, as one JSON
//! file. Usage: `RELATE_QUERY_THREADS=1 perf-det [--sf 0.1] [--store PATH]
//! [--data DIR] [--offline] [--qids 1,2] [--out FILE]`.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use relate_query_latency::counts::{count_query, require_single_worker, CountsReport};
use relate_query_latency::fetch::DataArgs;
use relate_query_latency::report::write_pretty_json;
use relate_query_latency::suite::{open_graph, GraphOptions};
use relate_query_latency::work_root;
use relate_query_latency::workload::{qid_parser, query, ScaleFactor, QIDS};

// The counts read the counting allocator; this binary alone installs it so
// the timed `query-latency` suite never pays for the counting.
#[global_allocator]
static A: relate_test_support::counting_alloc::Counting =
    relate_test_support::counting_alloc::Counting;

#[derive(Parser, Debug)]
#[command(
    name = "perf-det",
    about = "Exact work counts of the query-latency suite (ADR-0992)"
)]
struct Args {
    /// Scale factor: 0.1 or 1.
    #[arg(long, default_value = "0.1")]
    sf: ScaleFactor,
    /// Reuse the store at PATH (see `query-latency run --store`).
    #[arg(long)]
    store: Option<PathBuf>,
    #[command(flatten)]
    data: DataArgs,
    /// Fail instead of downloading a data set that is not cached.
    #[arg(long)]
    offline: bool,
    /// Comma-separated query ids, 1-30 (default: all 30).
    #[arg(long, value_delimiter = ',', value_parser = qid_parser())]
    qids: Vec<u32>,
    /// Report JSON path (default: <work root>/perf-det-sf<SF>.json).
    #[arg(long)]
    out: Option<PathBuf>,
}

fn run(args: Args) -> Result<PathBuf, String> {
    require_single_worker()?;
    let qids: Vec<u32> = if args.qids.is_empty() {
        QIDS.collect()
    } else {
        args.qids
    };
    // A repeated id would write two entries for one query, and a report
    // with a repeated id is refused by the comparison.
    let mut seen = std::collections::BTreeSet::new();
    if let Some(dup) = qids.iter().find(|q| !seen.insert(**q)) {
        return Err(format!("--qids names q{dup} twice"));
    }
    let queries = qids
        .iter()
        .map(|&q| query(q, args.sf))
        .collect::<Result<Vec<_>, _>>()?;
    let graph = GraphOptions {
        sf: args.sf,
        store: args.store,
        data_root: args.data.root(),
        download: !args.offline,
        ..GraphOptions::default()
    };
    let (db, _) = open_graph(&graph)?;
    let mut conn = db.connect().map_err(|e| format!("connecting: {e}"))?;
    let mut counts = Vec::with_capacity(queries.len());
    for q in &queries {
        let c = count_query(&mut conn, q)?;
        eprintln!(
            "perf-det: q{:<2} allocs {:>10} bytes {:>12} db_hits {:>10}",
            c.qid, c.allocs, c.alloc_bytes, c.db_hits
        );
        counts.push(c);
    }
    let out = args
        .out
        .unwrap_or_else(|| work_root().join(format!("perf-det-sf{}.json", args.sf)));
    write_pretty_json(&CountsReport::new(args.sf, counts), &out)?;
    Ok(out)
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(out) => {
            eprintln!("perf-det: wrote {}", out.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("perf-det: {e}");
            ExitCode::FAILURE
        }
    }
}
