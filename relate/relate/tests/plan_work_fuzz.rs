//! The planning-work fuzzer: a statement's front-end work (parse, lower,
//! bind, plan; `EXPLAIN` runs no execution) is bounded by an allocation count
//! linear in its text, whatever the nesting. A statement a few hundred bytes
//! long that costs millions of allocations is a defect even when its plan is
//! small and the nesting cap admits it.
//!
//! Layout: `plan_work_fuzz/generator.rs` (a seeded, budgeted, structure-aware
//! statement generator, a pure function of seed and index),
//! `plan_work_fuzz/oracle.rs` (the allocation bound and its canary),
//! `plan_work_fuzz/corpus.rs` (replay rows from past findings, with the
//! expected-failure handoff), `plan_work_fuzz/smoke.rs` (the drivers).
//!
//! Own binary because it installs a `#[global_allocator]`
//! (`docs/testing/test-binaries.md`), and its counters are process-global: the
//! one non-ignored `#[test]` owns them, running the oracle canary, the corpus
//! replay and the fixed-seed smoke in turn, so no sibling thread allocates
//! inside a measurement window and the printed digest repeats exactly. Run
//! with one query thread (`RELATE_QUERY_THREADS=1`) so the counts are exact.
//!
//! Per-PR smoke: `cargo test -p relate --test plan_work_fuzz -- --nocapture`
//! runs 4 fixed seeds, `RELATE_PLAN_FUZZ_INPUTS` inputs each (default 5000), and prints
//! `plan-work-fuzz digest: inputs=N allocs=S verdicts=H`. `N` and `H` (a hash
//! of every input's outcome and verdict) repeat exactly between runs; `S`
//! repeats to within a few allocations, because about one input in three
//! hundred plans with a count that differs by two or four between runs of one
//! build (measured: 11 of 4,003). The bound sits an order of magnitude above
//! the busiest generated input, so a verdict never depends on that jitter.
//!
//! Nightly: the `#[ignore]`d `plan_work_fuzz_nightly` reads
//! `RELATE_PLAN_FUZZ_SEED` (default 1) and `RELATE_PLAN_FUZZ_SECONDS`
//! (default 1200), runs until the deadline or the first finding, and prints
//! the seed, the input index and the failing input text.

#[path = "plan_work_fuzz/corpus.rs"]
mod corpus;
#[path = "plan_work_fuzz/generator.rs"]
mod generator;
#[path = "plan_work_fuzz/oracle.rs"]
mod oracle;
#[path = "plan_work_fuzz/smoke.rs"]
mod smoke;

use relate_test_support::counting_alloc::Counting;
use std::time::Duration;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// A positive integer from the environment, or `default` when unset. A
/// value that does not parse is a misconfigured run, not a default.
fn env_u64(name: &str, default: u64) -> u64 {
    match std::env::var(name) {
        Ok(value) => value
            .parse()
            .unwrap_or_else(|_| panic!("{name}={value:?} is not a non-negative integer")),
        Err(std::env::VarError::NotPresent) => default,
        Err(e) => panic!("{name} is unreadable: {e}"),
    }
}

#[test]
fn plan_work_fuzz() {
    relate_test_support::run_with_big_stack(|| {
        oracle::canary();
        assert_eq!(generator::input(5, 9), generator::input(5, 9));

        let (_db, mut conn) = oracle::warm_connection();
        let mut tally = smoke::Tally::new();

        let replay = corpus::replay(&mut conn);
        for (row, measurement) in corpus::ROWS.iter().zip(&replay.measurements) {
            println!(
                "plan-work-fuzz replay {}: len={} allocs={} bound={}",
                row.name,
                measurement.len,
                measurement.allocs,
                oracle::bound(measurement.len)
            );
            tally.add(measurement);
        }
        assert!(replay.failures.is_empty(), "{}", replay.failures.join("\n"));

        let per_seed = env_u64("RELATE_PLAN_FUZZ_INPUTS", smoke::DEFAULT_INPUTS_PER_SEED);
        let finding = smoke::smoke(&mut conn, per_seed, &mut tally);
        println!("{}", tally.digest());
        if let Some(finding) = finding {
            panic!("{}", finding.report());
        }
    });
}

#[test]
#[ignore = "time-boxed nightly run; RELATE_PLAN_FUZZ_SEED, RELATE_PLAN_FUZZ_SECONDS"]
fn plan_work_fuzz_nightly() {
    relate_test_support::run_with_big_stack(|| {
        let seed = env_u64("RELATE_PLAN_FUZZ_SEED", 1);
        let seconds = env_u64("RELATE_PLAN_FUZZ_SECONDS", 1200);
        let (_db, mut conn) = oracle::warm_connection();
        let mut tally = smoke::Tally::new();
        let finding = smoke::until(&mut conn, seed, Duration::from_secs(seconds), &mut tally);
        println!("plan-work-fuzz nightly: seed={seed} seconds={seconds}");
        println!("{}", tally.digest());
        match finding {
            Some(finding) => panic!("{}", finding.report()),
            None => println!("plan-work-fuzz nightly: no finding"),
        }
    });
}
