//! The similarity kernels' equivalence, edge-case, and timing tests.

use std::sync::Arc;

use relate_model::{Coord, VectorCoordKind};

use super::*;

/// ADR-0842's score bound for the f32-accumulation path (f32 query + f32
/// accumulation), measured at 5.96e-8.
const F32_ACCUM_BOUND: f64 = 1e-5;
/// ADR-0842's score bound for the aarch64 f16-query FMLAL cosine path,
/// measured at 1.38e-5.
const FMLAL_BOUND: f64 = 1e-4;

/// Sequential single-accumulator reference, the pre-ADR-0256 kernel.
fn cosine_raw_sequential(a: &[f64], b: &[f64]) -> f64 {
    let mut dot = 0.0;
    let mut na = 0.0;
    let mut nb = 0.0;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    dot / (na.sqrt() * nb.sqrt())
}

fn euclidean_squared_sequential(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum()
}

/// Deterministic LCG so the equivalence corpus is fixed across runs and
/// platforms. The float mapping over [`lcg_bits`]'s step, so the generator
/// constants live once.
fn lcg(state: &mut u64) -> f64 {
    ((lcg_bits(state) >> 11) as f64 / (1u64 << 53) as f64) - 0.5
}

fn value_list(coords: &[f64]) -> Arc<Vec<Value>> {
    Arc::new(coords.iter().map(|&x| Value::Float(x)).collect())
}

/// The reader-path oracle's input: `coords` widened by the model's one
/// widening, as a `Value` coordinate list.
fn widened_list(coords: &VectorCoords) -> Value {
    Value::List(value_list(&coords.to_f64_vec()))
}

/// ADR-0256: the unrolled kernels reorder only the f64 partial sums, so
/// every float32-rounded score — the CIP-121/CIP-214 user-visible
/// contract — matches the sequential reference bit-for-bit over a fixed
/// corpus of random, aligned, tail-carrying, and scale-varied inputs.
/// The `Value`-list kernels (the scan path) and the `Vec<f64>` kernels
/// (the reference path) round identically too.
#[test]
fn unrolled_kernels_round_identically_to_sequential() {
    let dims = [1, 2, 7, 8, 9, 15, 16, 17, 63, 64, 65, 127, 128, 1536];
    let mut state = 0x5eed_cafe_f00d_bee5u64;
    for &d in &dims {
        for trial in 0..200 {
            let scale = [1e-8, 1e-3, 1.0, 1e3][trial % 4];
            let a: Vec<f64> = (0..d).map(|_| lcg(&mut state) * scale).collect();
            let b: Vec<f64> = (0..d).map(|_| lcg(&mut state) * scale).collect();
            // The scan path: candidate as a Value coordinate list, query
            // facts hoisted per search, compared against the sequential
            // single-accumulator reference with the same rounding chain.
            let b_values = Value::List(value_list(&b));
            let coords = value_coords(&b_values).expect("list coordinates");
            let prepared = PreparedQuery::prepare(&a);
            assert_eq!(
                coords.score(StorableMetric::Cosine, &prepared),
                Some(round_f32(
                    (round_f32(cosine_raw_sequential(&a, &b)) + 1.0) / 2.0
                )),
                "cosine d={d} trial={trial}"
            );
            assert_eq!(
                coords.score(StorableMetric::Euclidean, &prepared),
                Some(round_f32(
                    1.0 / (1.0 + euclidean_squared_sequential(&a, &b))
                )),
                "euclidean d={d} trial={trial}"
            );
        }
    }
}

/// ADR-0705: a packed f32 row scores bit-identically to the same
/// coordinates walked as `Value`s, for both metrics, across aligned and
/// tail-carrying lengths, scales, and an all-zero row.
#[test]
fn packed_row_kernels_match_value_kernels_bit_for_bit() {
    let dims = [1, 2, 7, 8, 9, 15, 16, 17, 63, 64, 65, 127, 128, 384, 1536];
    let mut state = 0x0dd_ba11_cafe_f00du64;
    for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
        for &d in &dims {
            for trial in 0..100 {
                let scale = [1e-8, 1e-3, 1.0, 1e3][trial % 4];
                let query: Vec<f64> = (0..d).map(|_| lcg(&mut state) * scale).collect();
                // Candidates are f32-exact, as a FLOAT32 VECTOR stores them.
                let row: Vec<f32> = if trial == 0 {
                    vec![0.0; d]
                } else {
                    (0..d).map(|_| (lcg(&mut state) * scale) as f32).collect()
                };
                let packed = VectorCoords::from_f32(row.clone());
                let values = widened_list(&packed);
                let coords = value_coords(&values).expect("list coordinates");
                let prepared = PreparedQuery::prepare(&query);
                let from_values = coords.score(metric, &prepared);
                let from_row = similarity_row(metric, &prepared, &row);
                assert_eq!(
                    from_values.map(f64::to_bits),
                    from_row.map(f64::to_bits),
                    "{metric:?} d={d} trial={trial}"
                );
                // The exact packed entry (the rerank kernel) runs the same
                // f64 slice kernel and stays bit-identical.
                assert_eq!(
                    from_values.map(f64::to_bits),
                    similarity_coords_exact(metric, &prepared, &packed).map(f64::to_bits),
                    "exact packed {metric:?} d={d} trial={trial}"
                );
                // The bulk scan (ADR-0842) uses f32 accumulation: within the
                // stated bound, not bit-identical.
                if let (Some(exact), Some(scan)) =
                    (from_values, similarity_coords(metric, &prepared, &packed))
                {
                    assert!(
                        (scan - exact).abs() <= F32_ACCUM_BOUND,
                        "scan within bound {metric:?} d={d} trial={trial}: {scan} vs {exact}"
                    );
                }
            }
        }
    }
    let prepared = PreparedQuery::prepare(&[1.0, 2.0]);
    assert!(
        similarity_row(StorableMetric::Cosine, &prepared, &[1.0]).is_none(),
        "length mismatch skips"
    );
    let zero_query = PreparedQuery::prepare(&[0.0, 0.0]);
    assert!(
        similarity_row(StorableMetric::Cosine, &zero_query, &[1.0, 1.0]).is_none(),
        "zero query skips cosine"
    );
}

/// The two packed half-width families the kernels serve, so the test helpers
/// take the real two-variant domain instead of `VectorCoordKind` plus
/// `unreachable!` arms.
#[derive(Clone, Copy, Debug)]
enum Half {
    F16,
    Bf16,
}

/// A finite random pattern of `half` (an exponent field other than the
/// all-ones one), so the corpus exercises normals and subnormals but never
/// infinity or NaN — those take the edge test below.
fn finite_pattern(half: Half, state: &mut u64) -> u16 {
    loop {
        let pattern = (lcg_bits(state) >> 32) as u16;
        let exponent_all_ones = match half {
            Half::F16 => (pattern >> 10) & 0x1f == 0x1f,
            Half::Bf16 => (pattern >> 7) & 0xff == 0xff,
        };
        if !exponent_all_ones {
            return pattern;
        }
    }
}

/// One LCG step as raw bits (the same generator as [`lcg`] without the
/// float mapping), so a pattern can be any 16-bit field.
fn lcg_bits(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *state
}

fn pack(half: Half, patterns: Vec<u16>) -> VectorCoords {
    match half {
        Half::F16 => VectorCoords::from_f16_bits(patterns),
        Half::Bf16 => VectorCoords::from_bf16_bits(patterns),
    }
}

/// A normal-exponent pattern of `half` in a realistic embedding range
/// (roughly `2^-6 .. 2^6`), so the timing corpus exercises the decode the
/// way model output does — no subnormals or specials.
fn normal_pattern(half: Half, state: &mut u64) -> u16 {
    let sign = ((lcg_bits(state) >> 40) & 1) as u16;
    match half {
        Half::F16 => {
            let exp = 9 + (lcg_bits(state) % 13) as u16; // 9..=21
            let man = (lcg_bits(state) & 0x03ff) as u16;
            (sign << 15) | (exp << 10) | man
        }
        Half::Bf16 => {
            let exp = 120 + (lcg_bits(state) % 13) as u16; // 120..=132
            let man = (lcg_bits(state) & 0x007f) as u16;
            (sign << 15) | (exp << 7) | man
        }
    }
}

/// The previous generic path for one packed row: the reader kernel over
/// `coord_f64`. This is what [`similarity_coords`] ran for FLOAT16 and
/// BFLOAT16 before the half-width kernel, and it is the oracle here.
fn reader_path(
    metric: StorableMetric,
    prepared: &PreparedQuery<'_>,
    coords: &VectorCoords,
) -> Option<f64> {
    similarity(metric, prepared, coords.len(), |i| {
        Some(coords.coord_f64(i))
    })
}

/// Two scores agree when both skip, or both produce the same `f64` bits —
/// with NaN equal to NaN, since a NaN row's arithmetic is compared
/// semantically (both kernels run the same operations, so the payloads
/// match too, but the contract is the NaN-ness, not the payload).
fn scores_agree(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => (x.is_nan() && y.is_nan()) || x.to_bits() == y.to_bits(),
        _ => false,
    }
}

/// The exact half-width kernel is the previous `coord_f64` reader path — not
/// within a ulp: it widens each pattern with the same model decode and keeps
/// the reader's eight-lane accumulation order, so every finite score matches
/// bit for bit. This is the rerank entry (ADR-0842). The bulk scan of the
/// same coordinates is only within the f32-accumulation bound.
#[test]
fn packed_half_width_exact_path_matches_the_reader_path() {
    let dims = [
        1, 2, 7, 8, 9, 15, 16, 17, 63, 64, 65, 127, 128, 384, 1024, 1025,
    ];
    let mut state = 0x9a1f_16b1_7f10_beefu64;
    for kind in [Half::F16, Half::Bf16] {
        for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
            for &d in &dims {
                for trial in 0..40 {
                    let scale = [1e-3, 1.0, 1e3][trial % 3];
                    let query: Vec<f64> = (0..d).map(|_| lcg(&mut state) * scale).collect();
                    let prepared = PreparedQuery::prepare(&query);
                    let patterns = (0..d).map(|_| finite_pattern(kind, &mut state)).collect();
                    let coords = pack(kind, patterns);
                    let exact = reader_path(metric, &prepared, &coords);
                    assert_eq!(
                        exact.map(f64::to_bits),
                        similarity_coords_exact(metric, &prepared, &coords).map(f64::to_bits),
                        "{kind:?} {metric:?} d={d} trial={trial}"
                    );
                    // The bulk scan stays within ADR-0842's bound (F16 takes
                    // the f32 path; BF16 keeps the exact kernel).
                    if let (Some(exact), Some(scan)) =
                        (exact, similarity_coords(metric, &prepared, &coords))
                    {
                        assert!(
                            (scan - exact).abs() <= FMLAL_BOUND,
                            "scan within bound {kind:?} {metric:?} d={d} trial={trial}: \
                             {scan} vs {exact}"
                        );
                    }
                }
            }
        }
    }
}

/// The exact half-width kernel agrees with the reader path on the edge
/// patterns the packed form can hold: zeros and `-0.0`, the smallest
/// subnormal, the largest finite, both infinities, and NaN — plus an
/// all-zero row (the cosine skip) at an odd length. These are the exact
/// kernel's patterns (the bulk scan's f32 lanes have their own bounded
/// tests); finite and special results are compared by [`scores_agree`].
#[test]
fn half_width_kernel_matches_the_reader_path_on_edge_patterns() {
    let f16 = [
        0x0000u16, 0x8000, 0x0001, 0x03ff, 0x7bff, 0x7c00, 0xfc00, 0x7e00, 0x3c00, 0xc000,
    ];
    let bf16 = [
        0x0000u16, 0x8000, 0x0001, 0x007f, 0x7f7f, 0x7f80, 0xff80, 0x7fc0, 0x3f80, 0xc000,
    ];
    for (kind, edge) in [(Half::F16, &f16[..]), (Half::Bf16, &bf16[..])] {
        for &len in &[1usize, 3, 7, 9, 10] {
            let patterns = edge[..len].to_vec();
            let coords = pack(kind, patterns);
            let query: Vec<f64> = (0..len).map(|i| 0.5 + i as f64 * 0.25).collect();
            let prepared = PreparedQuery::prepare(&query);
            for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
                let reader = reader_path(metric, &prepared, &coords);
                let packed = similarity_coords_exact(metric, &prepared, &coords);
                assert!(
                    scores_agree(reader, packed),
                    "{kind:?} {metric:?} len={len}: {reader:?} vs {packed:?}"
                );
            }
        }
        // The all-zero row skips cosine and scores euclidean, at an odd
        // length.
        let zero = pack(kind, vec![0x0000; 5]);
        let prepared = PreparedQuery::prepare(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        assert!(scores_agree(
            reader_path(StorableMetric::Cosine, &prepared, &zero),
            similarity_coords_exact(StorableMetric::Cosine, &prepared, &zero),
        ));
        assert_eq!(
            reader_path(StorableMetric::Cosine, &prepared, &zero),
            None,
            "zero row skips cosine"
        );
    }
}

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
    use super::scan;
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

#[path = "timing.rs"]
mod timing;

/// The `f64` and integer families are not `f32` slices: they widen each
/// coordinate through the reader, and score exactly as the same widened
/// values do as a `Value` list. (The two half-width families have their own
/// packed kernel and are covered by the differential test above.)
#[test]
fn wide_families_score_like_their_widened_values() {
    let mut state = 0x16b1_7f10_a7be_5eedu64;
    let query: Vec<f64> = (0..37).map(|_| lcg(&mut state)).collect();
    let prepared = PreparedQuery::prepare(&query);
    let families = [
        VectorCoords::from_f64((0..37).map(|_| lcg(&mut state)).collect::<Vec<_>>()),
        VectorCoords::from_int((0..37).map(|i| i64::from(i % 5) + 1).collect::<Vec<_>>()),
    ];
    for coords in &families {
        assert!(coords.as_f32().is_none());
        let values = widened_list(coords);
        let reader_coords = value_coords(&values).expect("list coordinates");
        for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
            let reader = reader_coords.score(metric, &prepared);
            assert_eq!(
                reader.map(f64::to_bits),
                similarity_coords(metric, &prepared, coords).map(f64::to_bits),
                "{metric:?}"
            );
        }
    }
}

/// The slice kernel keeps the zero skip on the edge rows (all-zero, a lone
/// `f32` denormal, the largest finite `f32`) exactly as the reader kernel
/// reports them, bit for bit.
#[test]
fn slice_kernel_edge_rows_match_the_reader_kernel() {
    let query = PreparedQuery::prepare(&[1.0, 1.0, 1.0]);
    for row in [
        [0.0f32, 0.0, 0.0],
        [f32::from_bits(1), 0.0, 0.0],
        [f32::MAX, 0.0, 0.0],
        [-1.5, 2.5, -0.0],
    ] {
        let widened: Vec<f64> = row.iter().map(|&c| f64::from(c)).collect();
        let values = Value::List(value_list(&widened));
        for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
            let reader = value_coords(&values)
                .expect("list coordinates")
                .score(metric, &query);
            assert_eq!(
                reader.map(f64::to_bits),
                similarity_row(metric, &query, &row).map(f64::to_bits),
                "{metric:?} {row:?}"
            );
        }
    }
}

/// The kernels keep `vector_operand`'s skip contracts: a non-number or
/// non-finite coordinate, a non-list property, and an all-zero cosine
/// candidate all skip the candidate (None); euclidean has no zero
/// guard.
#[test]
fn value_kernels_keep_the_skip_contracts() {
    let query = [1.0, 0.0];
    let qn = query_norm(&query);
    let values = |coords: &[Value]| Value::List(Arc::new(coords.to_vec()));
    fn value_reader(coords: &[Value; 2]) -> impl Fn(usize) -> Option<f64> + '_ {
        move |i| value_coord(&coords[i])
    }

    // (The query/candidate length check lives in `similarity`.)
    let non_number = [Value::Int(1), Value::Null];
    assert!(
        cosine_lanes(&query, qn, 2, value_reader(&non_number)).is_none(),
        "non-number coordinate"
    );
    let non_finite = [Value::Float(f64::NAN), Value::Float(0.0)];
    assert!(
        cosine_lanes(&query, qn, 2, value_reader(&non_finite)).is_none(),
        "non-finite coordinate"
    );
    let zero = [Value::Float(0.0), Value::Float(0.0)];
    assert!(
        cosine_lanes(&query, qn, 2, value_reader(&zero)).is_none(),
        "zero-vector candidate"
    );
    assert!(
        euclidean_squared_lanes(&query, 2, value_reader(&zero)).is_some(),
        "euclidean has no zero guard"
    );
    assert!(value_coords(&Value::Null).is_none(), "null property");
    assert!(value_coords(&Value::Int(3)).is_none(), "scalar property");
    assert_eq!(
        value_coords(&values(&[Value::Float(1.0)])).map(|c| c.len()),
        Some(1)
    );
}

/// ADR-0772: a vector stored under the no-declaration kind is FLOAT16.
/// When every coordinate is exactly representable in binary16, the stored
/// value widens back to the same `f64` the FLOAT32 spelling holds, so the
/// score — and the ranking it orders — is bit-identical. The default costs
/// no recall on f16-exact embeddings.
#[test]
fn the_default_stored_kind_scores_identically_to_float32_when_exact() {
    use relate_model::DEFAULT_STORED_VECTOR_KIND;
    assert_eq!(DEFAULT_STORED_VECTOR_KIND, VectorCoordKind::Float16);
    // Multiples of 1/16 in [-1, 1): exact in both binary16 and binary32.
    let exact = |seed: i64, d: usize| -> Vec<f64> {
        (0..d)
            .map(|i| ((seed + i as i64).rem_euclid(32) as f64 - 16.0) / 16.0)
            .collect()
    };
    let build = |kind, xs: &[f64]| {
        Value::vector(
            kind,
            VectorCoords::from_coords(kind, xs.iter().map(|&x| Coord::F(x)))
                .expect("exact in both kinds"),
        )
    };
    let query = exact(3, 8);
    let prepared = PreparedQuery::prepare(&query);
    // A per-seed bit-identical score orders every candidate identically, so
    // the score equality is the whole recall-neutral proof.
    for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
        for seed in 0..24 {
            let xs = exact(seed, 8);
            let s32 = value_coords(&build(VectorCoordKind::Float32, &xs))
                .expect("a packed vector value has coordinates")
                .score(metric, &prepared)
                .expect("a finite vector scores");
            let s16 = value_coords(&build(DEFAULT_STORED_VECTOR_KIND, &xs))
                .expect("a packed vector value has coordinates")
                .score(metric, &prepared)
                .expect("a finite vector scores");
            assert_eq!(s32.to_bits(), s16.to_bits(), "{metric:?} seed={seed}");
        }
    }
}

/// The hardware block widen is the scalar model decode, eight coordinates at a
/// time: exhaustive over every 16-bit pattern, a NaN compared by NaN-ness (the
/// contract the score already uses). A baseline host resolves no capability
/// and the loop does not run; the exhaustive case must never enter the kernel
/// there (the x86-64 CI ISA gate).
#[test]
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn exhaustive_widen_matches_the_scalar_decode() {
    let Some(widen) = widen::capability() else {
        return;
    };
    for pattern in 0..=u16::MAX {
        let hardware = widen.block(&[pattern; 8]);
        let scalar = f16_bits_to_f32(pattern);
        for (lane, &hw) in hardware.iter().enumerate() {
            assert!(
                (hw.is_nan() && scalar.is_nan()) || hw.to_bits() == scalar.to_bits(),
                "pattern {pattern:#06x} lane {lane}: {hw:?} vs {scalar:?}"
            );
        }
    }
}

/// The exact FLOAT16 kernels agree on every host, for both metrics at aligned
/// and tail-carrying lengths: the fused scalar kernel
/// (`similarity_packed` with `f16_bits_to_f32`), the reader path (the same
/// widen), and — where the host has the conversion — the hardware block
/// kernel. The bulk scan of the same row is within the ADR-0842 bound.
#[test]
fn f16_hardware_block_kernel_matches_the_reader_path() {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let widen = widen::capability();
    let dims = [1, 7, 8, 9, 64, 65, 384, 1024, 1025];
    let mut state = 0x016b_10dd_ba11_f16b_u64;
    for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
        for &d in &dims {
            for trial in 0..20 {
                let query: Vec<f64> = (0..d).map(|_| lcg(&mut state)).collect();
                let prepared = PreparedQuery::prepare(&query);
                let bits: Vec<u16> = (0..d)
                    .map(|_| finite_pattern(Half::F16, &mut state))
                    .collect();
                let coords = VectorCoords::from_f16_bits(bits.clone());
                let packed_scalar =
                    similarity_packed(metric, &prepared, &bits, f16_bits_to_f32).map(f64::to_bits);
                let reader = reader_path(metric, &prepared, &coords).map(f64::to_bits);
                assert_eq!(
                    packed_scalar, reader,
                    "scalar kernel {metric:?} d={d} trial={trial}"
                );
                assert_eq!(
                    similarity_coords_exact(metric, &prepared, &coords).map(f64::to_bits),
                    reader,
                    "exact {metric:?} d={d} trial={trial}"
                );
                #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
                if let Some(widen) = widen {
                    let hardware = widen::similarity_f16_block(metric, &prepared, &bits, widen)
                        .map(f64::to_bits);
                    assert_eq!(hardware, reader, "hardware {metric:?} d={d} trial={trial}");
                }
                // The bulk scan (f32 accumulation / FMLAL) is bounded.
                if let (Some(exact), Some(scan)) = (
                    reader_path(metric, &prepared, &coords),
                    similarity_coords(metric, &prepared, &coords),
                ) {
                    assert!(
                        (scan - exact).abs() <= FMLAL_BOUND,
                        "bulk scan within bound {metric:?} d={d} trial={trial}: \
                         {scan} vs {exact}"
                    );
                }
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

/// ADR-0842: the packed families' `norm_sq` skip is exact because their
/// f32-exact coordinates cannot underflow when squared in f64. The `f64`
/// reader path has no such guarantee: a candidate of 1e-170 coordinates
/// squares to zero in f64 (below the smallest subnormal), yet it is a
/// nonzero candidate and must still score exactly as the `Value` walk did —
/// not be dropped. A genuinely all-zero candidate still skips cosine.
#[test]
fn f64_underflowing_norm_candidate_is_still_scored() {
    let dim = 4;
    let query: Vec<f64> = vec![1.0; dim];
    let prepared = PreparedQuery::prepare(&query);
    let tiny = Value::List(Arc::new(vec![Value::Float(1e-170); dim]));
    let coords = value_coords(&tiny).expect("list coordinates");
    for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
        let score = coords.score(metric, &prepared);
        assert!(
            score.is_some(),
            "{metric:?}: a nonzero underflowing-norm candidate must not be dropped"
        );
        // The direct outcome of the reader path for this input: the
        // candidate is parallel to the all-ones query, and every squared
        // coordinate underflows the f64 norm to zero, so the cosine is the
        // non-finite ratio the Value walk always produced while the
        // euclidean distance is the plain squared difference (four units).
        let want = match metric {
            StorableMetric::Cosine => Some(f64::INFINITY),
            StorableMetric::Euclidean => Some(round_f32(1.0 / (1.0 + 4.0))),
        };
        assert_eq!(score, want, "{metric:?}");
    }
    let zero = Value::List(Arc::new(vec![Value::Float(0.0); dim]));
    assert!(
        value_coords(&zero)
            .expect("list coordinates")
            .score(StorableMetric::Cosine, &prepared)
            .is_none(),
        "an all-zero candidate still skips cosine"
    );
}

#[test]
fn prepare_for_metric_enforces_cosine_norm_and_finiteness() {
    use relate_core::Error;

    // Cosine rejects zero, signed-zero, norm-underflow, norm-overflow, and
    // non-finite query vectors with ArgumentValue (`ArgumentError`).
    for bad in [
        &[0.0, 0.0, 0.0][..],
        &[-0.0, 0.0, -0.0][..],
        &[1e-200, 0.0, 0.0][..],
        &[1e200, 0.0, 0.0][..],
        &[f64::NAN, 1.0, 0.0][..],
        &[f64::INFINITY, 1.0, 0.0][..],
        &[f64::NEG_INFINITY, 1.0, 0.0][..],
    ] {
        let err = match PreparedQuery::prepare_for_metric(StorableMetric::Cosine, bad) {
            Ok(_) => panic!("cosine must reject {bad:?}"),
            Err(err) => err,
        };
        assert!(
            matches!(err, Error::ArgumentValue { .. }),
            "cosine {bad:?} must raise ArgumentValue, got {err:?}"
        );
        assert!(
            err.to_string()
                .contains("vector must have a positive, finite L2 norm and finite coordinates"),
            "unexpected cosine error message for {bad:?}: {err}"
        );
    }
    assert!(PreparedQuery::prepare_for_metric(StorableMetric::Cosine, &[1.0, 0.0, 0.0]).is_ok());

    // Euclidean accepts zero and subnormal query vectors, and rejects only
    // non-finite coordinates with ArgumentValue (`ArgumentError`).
    for ok in [
        &[0.0, 0.0, 0.0][..],
        &[-0.0, 0.0, 0.0][..],
        &[1e-200, 0.0, 0.0][..],
        &[1.0, 0.0, 0.0][..],
    ] {
        assert!(
            PreparedQuery::prepare_for_metric(StorableMetric::Euclidean, ok).is_ok(),
            "euclidean must accept {ok:?}"
        );
    }
    for bad in [
        &[f64::NAN, 1.0, 0.0][..],
        &[f64::INFINITY, 1.0, 0.0][..],
        &[f64::NEG_INFINITY, 1.0, 0.0][..],
    ] {
        let err = match PreparedQuery::prepare_for_metric(StorableMetric::Euclidean, bad) {
            Ok(_) => panic!("euclidean must reject {bad:?}"),
            Err(err) => err,
        };
        assert!(
            matches!(err, Error::ArgumentValue { .. }),
            "euclidean {bad:?} must raise ArgumentValue, got {err:?}"
        );
    }
}

#[test]
fn prepare_for_metric_rejects_coordinates_beyond_the_f32_range() {
    use relate_core::Error;

    for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
        for bad in [
            &[1.0, 2.0, 1e87][..],
            &[1.0, 2.0, -1e87][..],
            &[1e39, 0.0, 0.0][..],
            &[f64::MAX, 0.0, 0.0][..],
        ] {
            let err = match PreparedQuery::prepare_for_metric(metric, bad) {
                Ok(_) => panic!("{metric:?} must reject {bad:?}"),
                Err(err) => err,
            };
            assert!(
                matches!(err, Error::ArgumentValue { .. }),
                "{metric:?} {bad:?} must raise ArgumentValue, got {err:?}"
            );
        }
        for ok in [
            &[1.0, 2.0, 1e10][..],
            &[f64::from(f32::MAX), 0.0, 0.0][..],
            &[f64::from(f32::MIN), 0.0, 0.0][..],
        ] {
            assert!(
                PreparedQuery::prepare_for_metric(metric, ok).is_ok(),
                "{metric:?} must accept {ok:?}"
            );
        }
    }
}
