//! The bulk vector-scan kernels (ADR-0842): the query narrowed to f32 (or f16
//! on the aarch64 FEAT_FHM cosine path), products accumulated in f32 with
//! independent accumulators, flushed to f64 every 64 coordinates, final
//! reduction in f64. The user-visible score still goes through the f32
//! rounding chain; the exact rerank keeps the f64 kernel (ADR-0801).
//!
//! The bulk path is one [`PackedLanes`] source per packed width feeding the
//! shared [`score_packed`] shell, so the length guard, the zero-query skip and
//! the metric dispatch stay in one place. Only the accumulation differs from
//! the exact path. A query or a candidate outside the narrowed form's range
//! declines to the exact `f64` computation instead of scoring `NaN` or
//! dropping a candidate: a query the canonical `f32`/`f16` narrowing cannot
//! represent (non-finite, out of range, or a nonzero query underflowing to
//! all-zero), and a candidate whose f32 lanes overflow or whose squared norm
//! underflows to zero.

use std::sync::Arc;

use relate_model::VectorCoordKind;

use super::widen;
use super::{
    cosine_from_parts, f16_bits_to_f32, score_packed, PackedLanes, PreparedQuery, VectorCoords,
};

/// One block of sixteen coordinates; the flush period is in
/// [`widen::FLUSH_COORDS`] so the f32 and FMLAL kernels share one fact.
const BLOCKS_16: usize = widen::FLUSH_COORDS / 16;

/// The norm of a narrowed query in f64: `sqrt(sum(widen(c)^2))`.
fn narrowed_norm<T>(coords: impl Iterator<Item = T>, widen: impl Fn(T) -> f32) -> f64 {
    coords
        .map(|c| {
            let v = f64::from(widen(c));
            v * v
        })
        .sum::<f64>()
        .sqrt()
}

/// The one narrowing policy both query forms use: the narrowed norm, declined
/// when a nonzero query underflows to an all-zero narrowed form (its cosine
/// would be undefined). The all-zero fact comes from the prepared query, not
/// a second spelling.
fn narrowed_norm_or_decline<T>(
    zero: bool,
    coords: impl Iterator<Item = T>,
    widen: impl Fn(T) -> f32,
) -> Option<f64> {
    let norm = narrowed_norm(coords, widen);
    if !zero && norm == 0.0 {
        None
    } else {
        Some(norm)
    }
}

/// The prepared query facts the narrowing reads: the f64 coordinates and the
/// all-zero fact, so no constructor re-derives either.
pub(super) struct QueryFacts<'a> {
    pub(super) coords: &'a [f64],
    pub(super) zero: bool,
}

/// The query narrowed to f32, with its norm in f64. `None` when the canonical
/// FLOAT32 coercion refuses a coordinate (non-finite or out of range) or when
/// a nonzero query underflows to all-zero in f32.
struct F32Query {
    coords: Arc<[f32]>,
    norm: f64,
}

impl F32Query {
    fn new(facts: &QueryFacts<'_>) -> Option<Self> {
        let coords =
            match VectorCoords::coerce_f64s(VectorCoordKind::Float32, facts.coords.iter().copied())
            {
                Ok(VectorCoords::F32(coords)) => coords,
                _ => return None,
            };
        let norm = narrowed_norm_or_decline(facts.zero, coords.iter().copied(), |x| x)?;
        Some(Self { coords, norm })
    }
}

/// The query narrowed to f16, with its norm in f64 — the aarch64 FEAT_FHM
/// cosine form. `None` when a coordinate cannot narrow or a nonzero query
/// underflows to all-zero in f16.
#[cfg(target_arch = "aarch64")]
struct F16Query {
    bits: Arc<[u16]>,
    norm: f64,
}

#[cfg(target_arch = "aarch64")]
impl F16Query {
    fn new(facts: &QueryFacts<'_>) -> Option<Self> {
        let bits =
            match VectorCoords::coerce_f64s(VectorCoordKind::Float16, facts.coords.iter().copied())
            {
                Ok(VectorCoords::F16(bits)) => bits,
                _ => return None,
            };
        let norm = narrowed_norm_or_decline(facts.zero, bits.iter().copied(), f16_bits_to_f32)?;
        Some(Self { bits, norm })
    }
}

/// The aarch64 FMLAL path: the resolved capability beside the f16 query it
/// scores, so availability and the narrowed bits cannot disagree.
#[cfg(target_arch = "aarch64")]
struct F16Path {
    fhm: widen::Fhm,
    query: F16Query,
}

/// The bulk scan's query representations, built once per search. `None` when
/// the f32 narrowing fails, which declines the whole bulk path to the exact
/// kernel.
pub(super) struct ScanQuery {
    f32: F32Query,
    #[cfg(target_arch = "aarch64")]
    f16: Option<F16Path>,
}

impl ScanQuery {
    pub(super) fn new(facts: &QueryFacts<'_>) -> Option<Self> {
        let f32 = F32Query::new(facts)?;
        #[cfg(target_arch = "aarch64")]
        let f16 = widen::fhm_capability()
            .and_then(|fhm| F16Query::new(facts).map(|query| F16Path { fhm, query }));
        Some(Self {
            f32,
            #[cfg(target_arch = "aarch64")]
            f16,
        })
    }

    /// The raw f32-row cosine (zero-candidate skip applied).
    fn cosine_f32(&self, query: &PreparedQuery<'_>, row: &[f32]) -> Option<f64> {
        let (dot, norm_sq) = cosine_accum(&self.f32.coords, row, |b: &[f32; 16]| *b, |c| c);
        finish_cosine(dot, norm_sq, self.f32.norm, || {
            exact_cosine(query.coords(), query.norm, row, |c: f32| c)
        })
    }

    /// The raw f32-row squared euclidean distance.
    fn euclid_f32(&self, query: &PreparedQuery<'_>, row: &[f32]) -> f64 {
        let d = euclid_accum(&self.f32.coords, row, |b: &[f32; 16]| *b, |c| c);
        finish_euclid(d, || exact_euclid(query.coords(), row, |c: f32| c))
    }

    /// The raw FLOAT16-row cosine: the FMLAL f16-query path when the host has
    /// it, the f32-accumulation path otherwise. The tier decision has this one
    /// home.
    fn cosine_f16(
        &self,
        query: &PreparedQuery<'_>,
        row: &[u16],
        widen: Option<widen::F16Widen>,
    ) -> Option<f64> {
        #[cfg(target_arch = "aarch64")]
        if let Some(path) = &self.f16 {
            let (dot, norm_sq) = path.fhm.cosine(&path.query.bits, row);
            return finish_cosine(dot, norm_sq, path.query.norm, || {
                exact_cosine(query.coords(), query.norm, row, f16_bits_to_f32)
            });
        }
        let (dot, norm_sq) = cosine_accum(&self.f32.coords, row, f16_load(widen), f16_bits_to_f32);
        finish_cosine(dot, norm_sq, self.f32.norm, || {
            exact_cosine(query.coords(), query.norm, row, f16_bits_to_f32)
        })
    }

    /// The raw FLOAT16-row squared euclidean distance.
    fn euclid_f16(
        &self,
        query: &PreparedQuery<'_>,
        row: &[u16],
        widen: Option<widen::F16Widen>,
    ) -> f64 {
        let d = euclid_accum(&self.f32.coords, row, f16_load(widen), f16_bits_to_f32);
        finish_euclid(d, || exact_euclid(query.coords(), row, f16_bits_to_f32))
    }
}

/// Whether an f32-accumulated result needs the exact f64 fallback: a lane
/// overflowed (`inf`) or the squared norm underflowed to zero, which for a
/// nonzero candidate would otherwise drop or corrupt it.
fn use_exact(dot: f64, norm_sq: f64) -> bool {
    !dot.is_finite() || !norm_sq.is_finite() || norm_sq == 0.0
}

// ---------------- the exact per-row fallback (rare extremes) ----------------
/// The exact raw cosine for a row, through the canonical eight-lane kernel
/// the rerank uses, so the fallback is bit-identical to the exact path.
fn exact_cosine<T: Copy>(
    query: &[f64],
    query_norm: f64,
    row: &[T],
    widen: impl Fn(T) -> f32,
) -> Option<f64> {
    let (dot, norm_sq) = super::cosine_lanes_packed(query, row, &widen);
    cosine_from_parts(dot, norm_sq, query_norm)
}

/// The exact squared euclidean distance, through the canonical kernel.
fn exact_euclid<T: Copy>(query: &[f64], row: &[T], widen: impl Fn(T) -> f32) -> f64 {
    super::euclidean_squared_lanes_packed(query, row, &widen)
}

/// The one cosine finish for both tiers and both query forms: the exact
/// fallback for an extreme result, otherwise the zero-candidate skip and the
/// raw cosine.
fn finish_cosine(
    dot: f64,
    norm_sq: f64,
    query_norm: f64,
    exact: impl FnOnce() -> Option<f64>,
) -> Option<f64> {
    if use_exact(dot, norm_sq) {
        return exact();
    }
    cosine_from_parts(dot, norm_sq, query_norm)
}

/// The one euclidean finish: the exact fallback for an extreme result.
fn finish_euclid(d: f64, exact: impl FnOnce() -> f64) -> f64 {
    if d.is_finite() {
        d
    } else {
        exact()
    }
}

/// The packed families the bulk path scores — one typed view, matched once.
pub(super) enum Bulk<'a> {
    F32(&'a [f32]),
    F16(&'a [u16]),
}

/// The bulk view of a packed candidate, or `None` for a family the exact
/// kernel keeps. The one statement of the bulk subset.
pub(super) fn bulk(coords: &VectorCoords) -> Option<Bulk<'_>> {
    match coords {
        VectorCoords::F32(row) => Some(Bulk::F32(row)),
        VectorCoords::F16(bits) => Some(Bulk::F16(bits)),
        _ => None,
    }
}

/// The bulk scan score for one bulk view.
pub(super) fn score(
    metric: super::StorableMetric,
    query: &PreparedQuery<'_>,
    bulk: Bulk<'_>,
) -> Option<f64> {
    match bulk {
        Bulk::F32(row) => score_packed(metric, query, &F32ScanRow { row }),
        Bulk::F16(row) => score_packed(
            metric,
            query,
            &F16ScanRow {
                row,
                // Resolved once per row, not once per 8-coordinate block.
                widen: widen::capability(),
            },
        ),
    }
}

// ---------------- the PackedLanes sources ----------------
struct F32ScanRow<'a> {
    row: &'a [f32],
}

impl PackedLanes for F32ScanRow<'_> {
    fn len(&self) -> usize {
        self.row.len()
    }

    fn cosine_raw(&self, query: &PreparedQuery<'_>) -> Option<f64> {
        query.narrowed().cosine_f32(query, self.row)
    }

    fn euclidean_raw(&self, query: &PreparedQuery<'_>) -> Option<f64> {
        Some(query.narrowed().euclid_f32(query, self.row))
    }
}

struct F16ScanRow<'a> {
    row: &'a [u16],
    widen: Option<widen::F16Widen>,
}

impl PackedLanes for F16ScanRow<'_> {
    fn len(&self) -> usize {
        self.row.len()
    }

    fn cosine_raw(&self, query: &PreparedQuery<'_>) -> Option<f64> {
        query.narrowed().cosine_f16(query, self.row, self.widen)
    }

    fn euclidean_raw(&self, query: &PreparedQuery<'_>) -> Option<f64> {
        Some(query.narrowed().euclid_f16(query, self.row, self.widen))
    }
}

/// A block loader: 16 raw coordinates to 16 `f32` values.
fn f16_load(widen: Option<widen::F16Widen>) -> impl Fn(&[u16; 16]) -> [f32; 16] {
    move |rc| {
        let lo = widen::block8_with(widen, rc[0..8].try_into().expect("16 splits into two 8s"));
        let hi = widen::block8_with(widen, rc[8..16].try_into().expect("16 splits into two 8s"));
        let mut out = [0.0f32; 16];
        out[..8].copy_from_slice(&lo);
        out[8..].copy_from_slice(&hi);
        out
    }
}

// ---------------- the two f32-accumulation kernels ----------------
fn cosine_accum<T: Copy>(
    q: &[f32],
    row: &[T],
    load16: impl Fn(&[T; 16]) -> [f32; 16],
    decode1: impl Fn(T) -> f32,
) -> (f64, f64) {
    let mut dot = [0.0f32; 16];
    let mut norm = [0.0f32; 16];
    let mut dot64 = 0.0f64;
    let mut norm64 = 0.0f64;
    let mut blocks = 0;
    let (qb, qt) = q.as_chunks::<16>();
    let (rb, rt) = row.as_chunks::<16>();
    for (qc, rc) in qb.iter().zip(rb) {
        let cs = load16(rc);
        for l in 0..16 {
            dot[l] += qc[l] * cs[l];
            norm[l] += cs[l] * cs[l];
        }
        blocks += 1;
        if blocks == BLOCKS_16 {
            dot64 += dot.iter().map(|&x| f64::from(x)).sum::<f64>();
            norm64 += norm.iter().map(|&x| f64::from(x)).sum::<f64>();
            dot = [0.0; 16];
            norm = [0.0; 16];
            blocks = 0;
        }
    }
    dot64 += dot.iter().map(|&x| f64::from(x)).sum::<f64>();
    norm64 += norm.iter().map(|&x| f64::from(x)).sum::<f64>();
    for (&qv, &c) in qt.iter().zip(rt) {
        let cv = f64::from(decode1(c));
        dot64 += f64::from(qv) * cv;
        norm64 += cv * cv;
    }
    (dot64, norm64)
}

fn euclid_accum<T: Copy>(
    q: &[f32],
    row: &[T],
    load16: impl Fn(&[T; 16]) -> [f32; 16],
    decode1: impl Fn(T) -> f32,
) -> f64 {
    let mut dist = [0.0f32; 16];
    let mut sum64 = 0.0f64;
    let mut blocks = 0;
    let (qb, qt) = q.as_chunks::<16>();
    let (rb, rt) = row.as_chunks::<16>();
    for (qc, rc) in qb.iter().zip(rb) {
        let cs = load16(rc);
        for l in 0..16 {
            let d = qc[l] - cs[l];
            dist[l] += d * d;
        }
        blocks += 1;
        if blocks == BLOCKS_16 {
            sum64 += dist.iter().map(|&x| f64::from(x)).sum::<f64>();
            dist = [0.0; 16];
            blocks = 0;
        }
    }
    sum64 += dist.iter().map(|&x| f64::from(x)).sum::<f64>();
    for (&qv, &c) in qt.iter().zip(rt) {
        let d = f64::from(qv) - f64::from(decode1(c));
        sum64 += d * d;
    }
    sum64
}
