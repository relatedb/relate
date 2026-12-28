//! The ADR-0842 bulk-scan tests: the SSE2 twin against the portable kernel, the
//! f32-accumulation bound and ranking, and the decline-to-exact fallbacks. The
//! helpers shared with the common similarity tests live in
//! [`super::super::test_support`].

use relate_model::{Coord, VectorCoordKind};

#[cfg(target_arch = "x86_64")]
use super as scan;
#[cfg(target_arch = "x86_64")]
use super::super::test_support::{finite_pattern, Half};
use super::super::test_support::{lcg, FMLAL_BOUND};
use super::super::*;

/// The x86-64 build ships the SSE2 bulk twin (ADR-0842's shape is portable
/// source; SSE2 is in the x86-64 baseline the release build pins, so the twin
/// needs no runtime probe). The twin exists because the release recipe's thin
/// LTO leaves the portable loop scalar, and its thirty-two live `f32` lanes
/// (dot and norm) exceed x86-64's sixteen XMM registers, half of them spilling
/// to the stack on every lane update. It must score **bit-identically** to the
/// portable kernel — the same sixteen lanes, the same per-lane order, the same
/// 64-coordinate flush, the same f64 tail — not merely within the ADR-0842
/// bound, so the host's score cannot drift. The comparison covers the
/// differential tests' shapes: both packed families, both metrics, aligned and
/// tail-carrying lengths.
#[test]
#[cfg(target_arch = "x86_64")]
fn sse2_bulk_kernel_matches_the_portable_kernel_bit_for_bit() {
    let dims = [
        1, 2, 7, 15, 16, 17, 31, 32, 47, 63, 64, 65, 127, 128, 384, 1024, 1025,
    ];
    let mut state = 0x0842_5e24_0842_5e24_u64;
    let widen = widen::capability();
    for &d in &dims {
        for trial in 0..40 {
            let scale = [1e-3, 1.0, 1e3][trial % 3];
            let query: Vec<f64> = (0..d).map(|_| lcg(&mut state) * scale).collect();
            // The narrowed query the bulk path scores with.
            let q32: Vec<f32> = query.iter().map(|&x| x as f32).collect();
            let row: Vec<f32> = (0..d).map(|_| (lcg(&mut state) * scale) as f32).collect();
            let bits: Vec<u16> = (0..d)
                .map(|_| finite_pattern(Half::F16, &mut state))
                .collect();

            let (pd, pn) = scan::cosine_accum(&q32, &row, |b: &[f32; 16]| *b, |c| c);
            let (sd, sn) = scan::sse2::cosine_f32(&q32, &row);
            assert_eq!(
                (pd.to_bits(), pn.to_bits()),
                (sd.to_bits(), sn.to_bits()),
                "f32 cosine d={d} trial={trial}"
            );
            assert_eq!(
                scan::euclid_accum(&q32, &row, |b: &[f32; 16]| *b, |c| c).to_bits(),
                scan::sse2::euclid_f32(&q32, &row).to_bits(),
                "f32 euclid d={d} trial={trial}"
            );

            // Both FLOAT16 widen tiers: the host's block conversion (when it
            // has one) and the exact scalar decode.
            for tier in [widen, None] {
                let (pd, pn) =
                    scan::cosine_accum(&q32, &bits, scan::f16_load(tier), f16_bits_to_f32);
                let (sd, sn) = scan::sse2::cosine_f16(&q32, &bits, tier);
                assert_eq!(
                    (pd.to_bits(), pn.to_bits()),
                    (sd.to_bits(), sn.to_bits()),
                    "f16 cosine d={d} trial={trial}"
                );
                assert_eq!(
                    scan::euclid_accum(&q32, &bits, scan::f16_load(tier), f16_bits_to_f32)
                        .to_bits(),
                    scan::sse2::euclid_f16(&q32, &bits, tier).to_bits(),
                    "f16 euclid d={d} trial={trial}"
                );
            }
        }
    }
}

/// ADR-0842: the bulk scan's f32 accumulation (and the aarch64 FMLAL cosine
/// path) stays within the stated bound and preserves the top-k ranking, while
/// the exact rerank entry keeps the bit-identical f64 score. A clustered
/// corpus makes the ranking meaningful; near-duplicate queries exercise the
/// euclidean difference (the FMLAL algebraic identity is not used there).
#[test]
fn scan_accumulation_is_within_bound_and_keeps_ranking() {
    let dim = 256;
    let clusters = 16;
    let rows = 1500;
    let mut state = 0x0842_f16b_0842_f16bu64;
    let centers: Vec<Vec<f64>> = (0..clusters)
        .map(|_| (0..dim).map(|_| lcg(&mut state) * 5.0).collect())
        .collect();
    let data: Vec<Vec<f64>> = (0..rows)
        .map(|i| {
            let c = &centers[i % clusters];
            (0..dim).map(|j| c[j] + lcg(&mut state) * 0.2).collect()
        })
        .collect();
    let f16rows: Vec<VectorCoords> = data
        .iter()
        .map(|r| {
            let coords: Vec<Coord> = r
                .iter()
                .map(|&x| VectorCoordKind::Float16.coerce(x).expect("finite"))
                .collect();
            VectorCoords::from_coords(VectorCoordKind::Float16, coords.into_iter()).expect("packed")
        })
        .collect();
    let mut total_overlap = 0usize;
    let mut checked = 0usize;
    for k in 0..16 {
        let qi = (k * 97) % rows;
        let query: Vec<f64> = data[qi]
            .iter()
            .enumerate()
            .map(|(j, &x)| x + if j % 5 == 0 { 1e-3 } else { 0.0 })
            .collect();
        let prepared = PreparedQuery::prepare(&query);
        for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
            let mut exact_ranked: Vec<(f64, usize)> = Vec::with_capacity(rows);
            let mut scan_ranked: Vec<(f64, usize)> = Vec::with_capacity(rows);
            for (i, coords) in f16rows.iter().enumerate() {
                let exact =
                    similarity_coords_exact(metric, &prepared, coords).expect("finite row scores");
                let scan = similarity_coords(metric, &prepared, coords).expect("finite row scores");
                assert!(
                    (scan - exact).abs() <= FMLAL_BOUND,
                    "{metric:?} row {i}: scan {scan} vs exact {exact}"
                );
                exact_ranked.push((exact, i));
                scan_ranked.push((scan, i));
            }
            let top = |mut v: Vec<(f64, usize)>| {
                v.sort_by(|a, b| b.0.total_cmp(&a.0));
                v.into_iter().take(10).map(|x| x.1).collect::<Vec<_>>()
            };
            let exact_top = top(exact_ranked);
            let scan_top = top(scan_ranked);
            total_overlap += exact_top.iter().filter(|x| scan_top.contains(x)).count();
            checked += 1;
        }
    }
    // Measured 994/1000 for the f16-query cosine path; the bound here allows
    // a tie to swap one position per query on average.
    assert!(
        total_overlap * 100 >= checked * 10 * 99,
        "top-10 overlap {} of {}",
        total_overlap,
        checked * 10
    );
}

/// ADR-0842: a query the canonical f32 narrowing cannot represent declines
/// the bulk path and scores identically to the exact f64 kernel. A query
/// that underflows to all-zero in f32 (1e-50) must decline — never score
/// `NaN` or a fabricated zero direction. An out-of-range coordinate never
/// reaches the scan: `prepare_for_metric` rejects it.
#[test]
fn unrepresentable_queries_decline_to_the_exact_kernel() {
    let dim = 8;
    let half = VectorCoords::from_f16_bits(vec![
        0x3c00u16, 0x4000, 0x4200, 0x4400, 0x4500, 0x4600, 0x4700, 0x4800,
    ]);
    let single = VectorCoords::from_f32(vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
    let queries: [(&str, Vec<f64>); 1] = [("underflows to all-zero", vec![1e-50; dim])];
    for (label, q) in queries {
        let prepared = PreparedQuery::prepare(&q);
        for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
            for row in [&half, &single] {
                let exact = similarity_coords_exact(metric, &prepared, row);
                let scan = similarity_coords(metric, &prepared, row);
                assert!(
                    !scan.is_some_and(f64::is_nan),
                    "{label} {metric:?}: bulk scan scored NaN"
                );
                assert_eq!(
                    scan.map(f64::to_bits),
                    exact.map(f64::to_bits),
                    "{label} {metric:?} did not decline to the exact kernel"
                );
            }
        }
    }
}

/// ADR-0842: a FLOAT16 query whose coordinates all underflow to zero in f16
/// (1e-8 is fine in f32 but flushes to binary16 zero) declines the FMLAL
/// path — it must never produce a NaN cosine. The f32-query path answers,
/// within the f32-accumulation bound.
#[test]
fn f16_query_underflow_does_not_score_nan() {
    let dim = 8;
    let half = VectorCoords::from_f16_bits(vec![
        0x3c00u16, 0x4000, 0x4200, 0x4400, 0x4500, 0x4600, 0x4700, 0x4800,
    ]);
    let query = vec![1e-8; dim];
    let prepared = PreparedQuery::prepare(&query);
    for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
        let exact = similarity_coords_exact(metric, &prepared, &half).expect("finite");
        let scan = similarity_coords(metric, &prepared, &half).expect("finite");
        assert!(
            !scan.is_nan(),
            "{metric:?}: NaN from an f16-underflow query"
        );
        assert!(
            (scan - exact).abs() <= FMLAL_BOUND,
            "{metric:?}: {scan} vs {exact}"
        );
    }
}

/// ADR-0842: a candidate whose f32 lanes overflow (a FLOAT32 coordinate of
/// 1e20) or whose squared norm underflows (all coordinates 1e-30) falls back
/// to the exact f64 computation for that row — it is neither corrupted nor
/// dropped.
#[test]
fn extreme_magnitude_candidates_fall_back_to_exact() {
    let dim = 8;
    let query: Vec<f64> = (1..=8).map(|i| i as f64 / 8.0).collect();
    let prepared = PreparedQuery::prepare(&query);
    let overflow = VectorCoords::from_f32(vec![1e20, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    let underflow = VectorCoords::from_f32(vec![1e-30; dim]);
    for row in [&overflow, &underflow] {
        for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
            let exact = similarity_coords_exact(metric, &prepared, row);
            let scan = similarity_coords(metric, &prepared, row);
            assert_eq!(
                scan.map(f64::to_bits),
                exact.map(f64::to_bits),
                "{metric:?} extreme candidate did not fall back to the exact kernel"
            );
        }
    }
}

/// Cosine score of `row` against `query` through the bulk scan, and the exact
/// kernel's score for the same inputs.
fn scan_and_exact_cosine(query: &[f64], row: Vec<f32>) -> (Option<f64>, Option<f64>) {
    let prepared = PreparedQuery::prepare(query);
    let packed = VectorCoords::from_f32(row);
    (
        similarity_coords(StorableMetric::Cosine, &prepared, &packed),
        similarity_coords_exact(StorableMetric::Cosine, &prepared, &packed),
    )
}

/// Query components near 1e-30 against candidate components near 1e-16: every
/// `q*c` product (about 1e-46) underflows to zero in the f32 lanes while the
/// candidate norm is nonzero. The components vary per coordinate, so the pair is
/// not parallel and the true score is not derivable from the setup: it comes
/// from an f64 reference computed here, and sits far from the 0.5 a zero dot
/// scores.
#[test]
fn a_zero_f32_dot_over_underflowing_products_scores_the_exact_cosine() {
    for dim in [1, 8, 16, 17, 64, 65, 200] {
        let query: Vec<f64> = (0..dim)
            .map(|i| round_f32(1e-30 * (1 + i % 3) as f64))
            .collect();
        let row: Vec<f32> = (0..dim)
            .map(|i| (1e-16 * (1 + (i * 7 + i / 5) % 5) as f64) as f32)
            .collect();
        let (scan, exact) = scan_and_exact_cosine(&query, row.clone());
        // f64 reference over the f32-exact inputs, independent of the kernels.
        let dot: f64 = query.iter().zip(&row).map(|(q, &c)| q * f64::from(c)).sum();
        let qn = query.iter().map(|q| q * q).sum::<f64>().sqrt();
        let cn = row
            .iter()
            .map(|&c| f64::from(c) * f64::from(c))
            .sum::<f64>()
            .sqrt();
        let want = cosine_score(dot / (qn * cn));
        assert!(
            (want - 0.5).abs() > 0.1,
            "dim={dim}: reference {want} must be distinguishable from the zero-dot score"
        );
        assert_eq!(
            scan.map(f64::to_bits),
            exact.map(f64::to_bits),
            "dim={dim}: the bulk scan declines to the exact path"
        );
        let got = scan.unwrap_or_else(|| panic!("dim={dim}: the row must score"));
        assert!(
            (got - want).abs() < 1e-6,
            "dim={dim}: {got} vs reference {want}"
        );
    }
}

/// A candidate whose squared norm sits in the f32-subnormal band (about 1e-42
/// and 1e-44) against an ordinary-magnitude query: the norm product is far above
/// the dot threshold, so only the squared-norm clause catches it. The f32 lanes
/// rounded each square to a multiple of 2^-149, which moves the score by tens of
/// percent near 1e-44. Scan matches exact bit for bit and the f64 reference.
#[test]
fn a_subnormal_squared_norm_candidate_scores_the_exact_cosine() {
    for target_norm_sq in [1e-42f64, 1e-44] {
        for dim in [8, 16, 17, 65] {
            let query: Vec<f64> = (0..dim)
                .map(|i| round_f32(1.0 + (i % 3) as f64 * 0.5))
                .collect();
            let shape: Vec<f64> = (0..dim).map(|i| 1.0 + ((i * 5) % 7) as f64).collect();
            let k = (target_norm_sq / shape.iter().map(|s| s * s).sum::<f64>()).sqrt();
            let row: Vec<f32> = shape.iter().map(|s| (s * k) as f32).collect();
            let (scan, exact) = scan_and_exact_cosine(&query, row.clone());
            let dot: f64 = query.iter().zip(&row).map(|(q, &c)| q * f64::from(c)).sum();
            let qn = query.iter().map(|q| q * q).sum::<f64>().sqrt();
            let cn = row
                .iter()
                .map(|&c| f64::from(c) * f64::from(c))
                .sum::<f64>()
                .sqrt();
            let want = cosine_score(dot / (qn * cn));
            let ctx = format!("norm_sq={target_norm_sq:e} dim={dim}");
            assert_eq!(
                scan.map(f64::to_bits),
                exact.map(f64::to_bits),
                "{ctx}: declines to the exact path"
            );
            let got = scan.unwrap_or_else(|| panic!("{ctx}: the row must score"));
            assert!(
                (got - want).abs() < 1e-6,
                "{ctx}: {got} vs reference {want}"
            );
        }
    }
}

/// The decline rule itself: a dot is trusted only when the norm product
/// is comfortably above the smallest normal f32.
#[test]
fn use_exact_keeps_orthogonal_rows_on_the_fast_path() {
    // Orthogonal rows at ordinary magnitudes: dot == 0, norms ~1.
    assert!(!super::use_exact(0.0, 1.0, 1.0));
    assert!(!super::use_exact(0.0, 1e-8, 1e-8));
    // Ordinary squared norm with a nonzero dot stays on the fast path too.
    assert!(!super::use_exact(0.5, 1.0, 1.0));
    // A squared norm in the subnormal band declines even with a large query.
    assert!(super::use_exact(0.5, 1e-42, 1.0));
    assert!(super::use_exact(0.0, 1e-44, 1.0));
    // Norm product 1e-46 < f32::MIN_POSITIVE: the zero cannot be trusted.
    assert!(super::use_exact(0.0, 1e-32, 1e-30));
    // A nonzero dot (the f64 tail's share) is no better: the lanes lost the rest.
    assert!(super::use_exact(1e-46, 1e-32, 1e-30));
    // The pre-existing declines stand.
    assert!(super::use_exact(f64::INFINITY, 1.0, 1.0));
    assert!(super::use_exact(0.0, 0.0, 1.0));
}

/// Orthogonal rows at ordinary magnitudes still score exactly 0.
#[test]
fn orthogonal_rows_at_ordinary_magnitudes_still_score_zero_cosine() {
    let query = vec![1.0f64, 0.0, 0.0, 0.0];
    let (scan, exact) = scan_and_exact_cosine(&query, vec![0.0, 1.0, 0.0, 0.0]);
    assert_eq!(scan, Some(0.5));
    assert_eq!(exact, Some(0.5));
}

/// A block of candidates where one row underflows and its neighbours do not:
/// each row carries its expected score and whether it must decline to the exact
/// kernel. A declined row matches the exact kernel bit for bit; a fast-path row
/// stays within f32 accumulation noise of the expected value.
#[test]
fn an_underflowing_row_does_not_disturb_its_neighbours() {
    let dim = 32;
    let query = vec![1e-30f64; dim];
    let prepared = PreparedQuery::prepare(&query);
    // (row, declines to exact, expected score)
    let rows: [(Vec<f32>, bool, f64); 4] = [
        // Parallel, norm product 1e-45: declines.
        (vec![1e-16; dim], true, 1.0),
        // Parallel at ordinary magnitude: fast path.
        (vec![1.0; dim], false, 1.0),
        // Alternating signs cancel exactly: fast path, exactly 0.5.
        (
            (0..dim)
                .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
                .collect(),
            false,
            0.5,
        ),
        // One unit coordinate: cosine 1/sqrt(dim).
        (
            (0..dim).map(|i| if i == 0 { 1.0 } else { 0.0 }).collect(),
            false,
            cosine_score(1.0 / (dim as f64).sqrt()),
        ),
    ];
    for (i, (row, declines, want)) in rows.into_iter().enumerate() {
        let packed = VectorCoords::from_f32(row);
        let scan = similarity_coords(StorableMetric::Cosine, &prepared, &packed).expect("scored");
        let exact =
            similarity_coords_exact(StorableMetric::Cosine, &prepared, &packed).expect("scored");
        if declines {
            assert_eq!(scan.to_bits(), exact.to_bits(), "row {i}: declined row");
        }
        assert!((scan - want).abs() < 1e-6, "row {i}: {scan} vs {want}");
        assert!(
            (exact - want).abs() < 1e-6,
            "row {i}: exact {exact} vs {want}"
        );
    }
}

/// Euclidean needs no decline rule for this underflow: its score
/// `1 / (1 + d)` rounds to 1 for any `d` the f32 lanes can lose.
#[test]
fn euclidean_scores_agree_with_exact_for_underflowing_magnitudes() {
    let dim = 24;
    let query = vec![1e-30f64; dim];
    let prepared = PreparedQuery::prepare(&query);
    let packed = VectorCoords::from_f32(vec![1e-16f32; dim]);
    assert_eq!(
        similarity_coords(StorableMetric::Euclidean, &prepared, &packed),
        similarity_coords_exact(StorableMetric::Euclidean, &prepared, &packed)
    );
}
