//! Timing-only harnesses for the vector score kernels. Every test here is
//! `#[ignore]`d: run one in release with
//! `cargo test --release -p relate-executor --lib <name> -- --ignored --nocapture`.
//! The kernels are scored back to back within each round so a load burst hits
//! every variant, and the least-disturbed round is kept per variant.

use std::hint::black_box;
use std::time::Instant;

use relate_model::VectorCoords;

use super::super::{similarity, similarity_coords};
use super::super::{similarity_row, PreparedQuery};
use super::{finite_pattern, lcg, normal_pattern, pack, Half};
use crate::vector_config::StorableMetric;

const DIM: usize = 1024;
const ROWS: usize = 20_000;
const ROUNDS: usize = 9;

/// One corpus row per `ROWS`, each `DIM` `half` patterns drawn from
/// `pattern` — the one shape every packed variant shares.
fn packed_rows(
    half: Half,
    pattern: fn(Half, &mut u64) -> u16,
    state: &mut u64,
) -> Vec<VectorCoords> {
    (0..ROWS)
        .map(|_| pack(half, (0..DIM).map(|_| pattern(half, state)).collect()))
        .collect()
}

/// The `f32` twin of [`packed_rows`]: `ROWS` rows of `DIM` stored-f32
/// coordinates.
fn f32_rows(state: &mut u64) -> Vec<VectorCoords> {
    (0..ROWS)
        .map(|_| VectorCoords::from_f32((0..DIM).map(|_| lcg(state) as f32).collect::<Vec<_>>()))
        .collect()
}

/// One timed corpus: the rows scored and the label printed with its timing.
struct Variant {
    label: &'static str,
    rows: Vec<VectorCoords>,
}

/// Time one variant once, over its rows, through the production
/// [`similarity_coords`] dispatch every family shares.
fn time_variant(variant: &Variant, metric: StorableMetric, prepared: &PreparedQuery<'_>) -> f64 {
    let start = Instant::now();
    let mut acc = 0.0;
    for coords in &variant.rows {
        acc += similarity_coords(metric, prepared, coords)
            .expect("timed rows are dimension-matched and non-zero");
    }
    black_box(acc);
    start.elapsed().as_secs_f64()
}

/// Per-row exact-rescore cost by stored family at dim 1024, with every variant
/// timed in one interleaved round and the least-disturbed round kept per
/// variant.
#[test]
#[ignore = "timing harness, run explicitly in release"]
fn half_width_rescore_ns_per_row() {
    let mut state = 0x16b1_16b1_16b1_16b1u64;
    let query: Vec<f64> = (0..DIM).map(|_| lcg(&mut state)).collect();
    let prepared = PreparedQuery::prepare(&query);
    // The f32 rows come first: `best[0]` is the baseline every ratio divides
    // by, so the baseline is the same slot the f32 corpus is timed into.
    let variants = [
        // A realistic corpus: normal-exponent embeddings, as a model emits them.
        Variant {
            label: "f32",
            rows: f32_rows(&mut state),
        },
        Variant {
            label: "f16 (normal rows)",
            rows: packed_rows(Half::F16, normal_pattern, &mut state),
        },
        // The adversarial corpus: uniformly random finite patterns, ~3% of them
        // subnormal, so every row takes the exact general decode.
        Variant {
            label: "f16 all-patterns",
            rows: packed_rows(Half::F16, finite_pattern, &mut state),
        },
        Variant {
            label: "bf16",
            rows: packed_rows(Half::Bf16, normal_pattern, &mut state),
        },
    ];
    for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
        let mut best = vec![f64::MAX; variants.len()];
        for _round in 0..ROUNDS {
            for (variant, slot) in variants.iter().zip(best.iter_mut()) {
                let seconds = time_variant(variant, metric, &prepared);
                *slot = slot.min(seconds);
            }
        }
        let ns_per_row = |seconds: f64, rows: usize| seconds * 1e9 / rows as f64;
        let f32_ns = ns_per_row(best[0], variants[0].rows.len());
        for (variant, seconds) in variants.iter().zip(&best) {
            let per_row = ns_per_row(*seconds, variant.rows.len());
            println!(
                "dim={DIM} {metric:?} {}: {:.3} ns/row ({:.2}x f32)",
                variant.label,
                per_row,
                per_row / f32_ns
            );
        }
    }
}

/// ns-per-coordinate of the reader kernel (the pre-slice scan body) against
/// the slice kernel over the same packed rows, alternating rounds.
#[test]
#[ignore = "timing harness, run explicitly in release"]
fn kernel_ns_per_coordinate() {
    for (rows, dim) in [(100_000usize, 384usize), (20_000, 1024)] {
        let mut state = 0x7a11_ed00_5eed_beefu64;
        let data: Vec<f32> = (0..rows * dim).map(|_| lcg(&mut state) as f32).collect();
        let query: Vec<f64> = (0..dim).map(|_| lcg(&mut state)).collect();
        let prepared = PreparedQuery::prepare(&query);
        for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
            let mut best_reader = f64::MAX;
            let mut best_slice = f64::MAX;
            for _round in 0..7 {
                let start = Instant::now();
                let mut acc = 0.0;
                for row in data.chunks_exact(dim) {
                    acc += similarity(metric, &prepared, dim, |i| Some(f64::from(row[i])))
                        .unwrap_or(0.0);
                }
                black_box(acc);
                best_reader = best_reader.min(start.elapsed().as_secs_f64());
                let start = Instant::now();
                let mut acc = 0.0;
                for row in data.chunks_exact(dim) {
                    acc += similarity_row(metric, &prepared, row).unwrap_or(0.0);
                }
                black_box(acc);
                best_slice = best_slice.min(start.elapsed().as_secs_f64());
            }
            let coords = (rows * dim) as f64;
            println!(
                "{rows}x{dim} {metric:?}: reader {:.3} ns/coord, slice {:.3} ns/coord, slice/reader {:.3}",
                best_reader * 1e9 / coords,
                best_slice * 1e9 / coords,
                best_slice / best_reader
            );
        }
    }
}
