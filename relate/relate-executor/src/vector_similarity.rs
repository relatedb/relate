//! CIP-121/CIP-214 vector similarity, matching Neo4j float32 rounding.
//! The stored vector-index option schema (the metric narrowing, the key
//! table, the one parse) lives in [`crate::vector_config`]; this module
//! owns the scoring kernels and the one candidate-coordinate reader
//! ([`CandidateCoords`], ADR-0706) every ranked scan scores through.

use relate_core::Value;
use relate_model::{bf16_bits_to_f32, f16_bits_to_f32, VectorCoords};

use crate::vector_config::StorableMetric;

fn round_f32(x: f64) -> f64 {
    x as f32 as f64
}
/// Eight independent dot-product accumulators. The split into lanes is the
/// only reordering versus a single-accumulator loop; it breaks the
/// serial dependency chain so the compiler can vectorize the loop. The
/// `round_f32` results are contract-identical to the sequential loop
/// (see the equivalence tests below, ADR-0256).
fn dot_unrolled(a: &[f64], b: &[f64]) -> f64 {
    let mut lanes = [0.0f64; 8];
    let mut i = 0;
    while i + 8 <= a.len() {
        lanes[0] += a[i] * b[i];
        lanes[1] += a[i + 1] * b[i + 1];
        lanes[2] += a[i + 2] * b[i + 2];
        lanes[3] += a[i + 3] * b[i + 3];
        lanes[4] += a[i + 4] * b[i + 4];
        lanes[5] += a[i + 5] * b[i + 5];
        lanes[6] += a[i + 6] * b[i + 6];
        lanes[7] += a[i + 7] * b[i + 7];
        i += 8;
    }
    let mut dot = lanes.iter().sum();
    while i < a.len() {
        dot += a[i] * b[i];
        i += 1;
    }
    dot
}

/// The scan score for the stored metric — the `Value`-coordinate entry
/// point of [`similarity`], the one kernel below both scan paths.
pub(crate) fn similarity_values(
    metric: StorableMetric,
    query: &PreparedQuery<'_>,
    candidate: &[Value],
) -> Option<f64> {
    similarity(metric, query, candidate.len(), |i| {
        value_coord(&candidate[i])
    })
}

/// The scan score of one packed row — the slice kernel of ADR-0706:
/// [`similarity_values`](self::similarity_values)' twin over a packed
/// coordinate buffer, one kernel
/// ([`cosine_lanes_packed`], [`euclidean_squared_lanes_packed`]) that keeps
/// the eight-lane accumulation order of the reader kernels, so the score is
/// bit-identical. `widen` maps each element to the `f32` its family holds —
/// the identity for an `f32` row, the model's decode for a two-byte family —
/// and is monomorphized, so each family keeps its own codegen, not a
/// hand-kept twin. The skip contracts left here are the query's guards and
/// the all-zero cosine candidate.
fn similarity_packed<T: Copy>(
    metric: StorableMetric,
    query: &PreparedQuery<'_>,
    row: &[T],
    widen: impl Fn(T) -> f32,
) -> Option<f64> {
    if !query_fits(query, row.len()) {
        return None;
    }
    match metric {
        StorableMetric::Cosine if query.zero => None,
        StorableMetric::Cosine => {
            let (dot, norm_sq) = cosine_lanes_packed(query.coords, row, &widen);
            cosine_from_parts(dot, norm_sq, query.norm)
        }
        StorableMetric::Euclidean => Some(euclidean_score(euclidean_squared_lanes_packed(
            query.coords,
            row,
            &widen,
        ))),
    }
}

/// The scan score of one packed `f32` row (an `f32`-family `VECTOR` value):
/// [`similarity_packed`] with the identity widen. The skip contracts are the
/// query's guards and the all-zero cosine candidate.
pub(crate) fn similarity_row(
    metric: StorableMetric,
    query: &PreparedQuery<'_>,
    row: &[f32],
) -> Option<f64> {
    similarity_packed(metric, query, row, |c: f32| c)
}

/// The scan score of a packed `VECTOR` value's own coordinates
/// (ADR-0706): [`similarity_values`](self::similarity_values)' twin over the
/// value's stored family. The family is matched once: an `f32` buffer and the
/// two two-byte families run the one packed kernel with their own widen
/// (widening each pattern in place, without a per-row allocation); the `f64`
/// and integer families widen each coordinate (an integer coordinate's was
/// `as f64`), so every score is bit-identical to the `Value` walk's.
pub(crate) fn similarity_coords(
    metric: StorableMetric,
    query: &PreparedQuery<'_>,
    coords: &VectorCoords,
) -> Option<f64> {
    match coords {
        VectorCoords::F32(row) => similarity_row(metric, query, row),
        VectorCoords::F16(bits) => similarity_packed(metric, query, bits, f16_bits_to_f32),
        VectorCoords::Bf16(bits) => similarity_packed(metric, query, bits, bf16_bits_to_f32),
        VectorCoords::F64(_) | VectorCoords::Int(_) => {
            similarity(metric, query, coords.len(), |i| Some(coords.coord_f64(i)))
        }
    }
}

/// The query-side skip guard both score entry points share: a scan scores a
/// candidate only against a non-empty query of the candidate's length.
fn query_fits(query: &PreparedQuery<'_>, len: usize) -> bool {
    !query.coords.is_empty() && query.coords.len() == len
}

/// The one scan score (ADR-0705): the query's length and zero guards,
/// the exhaustive [`StorableMetric`] dispatch and the CIP-121/CIP-214
/// rounding chains, over a reader-parameterized coordinate source — the
/// `Value` walk's fallible [`value_coord`] or the packed row's
/// infallible widen. Monomorphized per entry point, so the two
/// coordinate sources keep their own codegen and stay bit-identical by
/// construction, not by maintenance. The skip contracts are [`query_fits`]
/// (an empty or length-mismatched query), a non-finite coordinate, and the
/// all-zero cosine candidate (the packed-row twin spells that last one in
/// [`cosine_from_parts`]); all skip (None). The zero-query guard is
/// cosine's only (a zero query has no direction; euclidean distance
/// stays defined).
fn similarity(
    metric: StorableMetric,
    query: &PreparedQuery<'_>,
    len: usize,
    reader: impl Fn(usize) -> Option<f64>,
) -> Option<f64> {
    if !query_fits(query, len) {
        return None;
    }
    match metric {
        StorableMetric::Cosine if query.zero => None,
        StorableMetric::Cosine => Some(cosine_score(cosine_lanes(
            query.coords,
            query.norm,
            len,
            reader,
        )?)),
        StorableMetric::Euclidean => Some(euclidean_score(euclidean_squared_lanes(
            query.coords,
            len,
            reader,
        )?)),
    }
}

/// The one eight-lane cosine pass (ADR-0705): dot lanes and
/// candidate-norm lanes over `len` coordinates, with `reader(i)` reading
/// the coordinate at `i` — the `Value` walk's fallible [`value_coord`]
/// or the packed row's infallible widen. Monomorphized per caller, so
/// each twin keeps its own codegen and the two spellings stay
/// bit-identical by construction, not by maintenance. The caller
/// guarantees `len == query.len()` ([`similarity`]'s length guard).
fn cosine_lanes(
    query: &[f64],
    query_norm: f64,
    len: usize,
    reader: impl Fn(usize) -> Option<f64>,
) -> Option<f64> {
    let mut dot = [0.0f64; 8];
    let mut norm = [0.0f64; 8];
    let mut any_nonzero = false;
    let mut i = 0;
    while i + 8 <= len {
        for lane in 0..8 {
            let c = reader(i + lane)?;
            dot[lane] += query[i + lane] * c;
            norm[lane] += c * c;
            any_nonzero |= c != 0.0;
        }
        i += 8;
    }
    let mut dot_sum: f64 = dot.iter().sum();
    let mut norm_sum: f64 = norm.iter().sum();
    while i < len {
        let c = reader(i)?;
        dot_sum += query[i] * c;
        norm_sum += c * c;
        any_nonzero |= c != 0.0;
        i += 1;
    }
    if !any_nonzero {
        return None;
    }
    Some(dot_sum / (query_norm * norm_sum.sqrt()))
}

/// A packed row's dot and squared norm in one fused pass, in the reader
/// kernel's eight-lane accumulation order, so the pair equals the reader
/// kernel's bit for bit. `widen` maps each element to the `f32` its family
/// holds — the identity for an `f32` row, the model's decode for a two-byte
/// family — and is monomorphized, so each caller keeps its own codegen. The
/// caller guarantees `query.len() == row.len()`.
fn cosine_lanes_packed<T: Copy>(query: &[f64], row: &[T], widen: &impl Fn(T) -> f32) -> (f64, f64) {
    let mut dot = [0.0f64; 8];
    let mut norm = [0.0f64; 8];
    let (q_blocks, q_tail) = query.as_chunks::<8>();
    let (r_blocks, r_tail) = row.as_chunks::<8>();
    for (qc, rc) in q_blocks.iter().zip(r_blocks) {
        for lane in 0..8 {
            let c = f64::from(widen(rc[lane]));
            dot[lane] += qc[lane] * c;
            norm[lane] += c * c;
        }
    }
    let mut dot_sum: f64 = dot.iter().sum();
    let mut norm_sum: f64 = norm.iter().sum();
    for (&qv, &c) in q_tail.iter().zip(r_tail) {
        let c = f64::from(widen(c));
        dot_sum += qv * c;
        norm_sum += c * c;
    }
    (dot_sum, norm_sum)
}

/// The cosine from a packed row's dot and squared norm, with the all-zero
/// candidate skip (`None`). The reader kernel reaches the same skip through
/// its per-coordinate `any_nonzero` flag; a squared `f32`-exact coordinate
/// cannot underflow in `f64`, so `norm_sq == 0.0` holds exactly when every
/// coordinate is zero and the two spellings agree on every row.
fn cosine_from_parts(dot: f64, norm_sq: f64, query_norm: f64) -> Option<f64> {
    if norm_sq == 0.0 {
        return None;
    }
    Some(cosine_score(dot / (query_norm * norm_sq.sqrt())))
}

/// [`cosine_lanes_packed`]'s squared-euclidean twin (the same lanes, order,
/// and element widen).
fn euclidean_squared_lanes_packed<T: Copy>(
    query: &[f64],
    row: &[T],
    widen: &impl Fn(T) -> f32,
) -> f64 {
    let mut dist = [0.0f64; 8];
    let (q_blocks, q_tail) = query.as_chunks::<8>();
    let (r_blocks, r_tail) = row.as_chunks::<8>();
    for (qc, rc) in q_blocks.iter().zip(r_blocks) {
        for lane in 0..8 {
            let d = qc[lane] - f64::from(widen(rc[lane]));
            dist[lane] += d * d;
        }
    }
    let mut sum: f64 = dist.iter().sum();
    for (&qv, &c) in q_tail.iter().zip(r_tail) {
        let d = qv - f64::from(widen(c));
        sum += d * d;
    }
    sum
}

/// The one eight-lane squared-euclidean pass (ADR-0705), with the same
/// reader parameterization as [`cosine_lanes`].
fn euclidean_squared_lanes(
    query: &[f64],
    len: usize,
    reader: impl Fn(usize) -> Option<f64>,
) -> Option<f64> {
    let mut dist = [0.0f64; 8];
    let mut i = 0;
    while i + 8 <= len {
        for lane in 0..8 {
            let c = reader(i + lane)?;
            let d = query[i + lane] - c;
            dist[lane] += d * d;
        }
        i += 8;
    }
    let mut dist_sum: f64 = dist.iter().sum();
    while i < len {
        let c = reader(i)?;
        let d = query[i] - c;
        dist_sum += d * d;
        i += 1;
    }
    Some(dist_sum)
}

/// The CIP-121 cosine score chain (ADR-0256): the kernel's raw cosine,
/// rounded to the float32 contract, mapped to `[0, 1]`, rounded again —
/// one spelling shared by the `Value` and packed-row dispatches, so the
/// user-visible score contract cannot drift between them (ADR-0705).
pub(crate) fn cosine_score(raw: f64) -> f64 {
    round_f32((round_f32(raw) + 1.0) / 2.0)
}

/// The CIP-214 euclidean score chain (ADR-0256): `1 / (1 + d²)` at the
/// same float32 rounding contract, one spelling for both dispatches.
fn euclidean_score(squared_distance: f64) -> f64 {
    round_f32(1.0 / (1.0 + squared_distance))
}

/// One `Value` list coordinate. `None` when the entry is not a finite
/// number — the candidate-skip half of `vector_operand`'s contract
/// (ADR-0256: scan candidates are never converted to a fresh `Vec<f64>`).
pub(crate) fn value_coord(value: &Value) -> Option<f64> {
    match value {
        Value::Int(x) => Some(*x as f64),
        Value::Float(x) if x.is_finite() => Some(*x),
        _ => None,
    }
}

/// A candidate property's coordinates: a packed `VECTOR` (ADR-0706) or a
/// plain list. `None` skips the candidate, exactly as `vector_operand`
/// does. The one reader both scan shapes score through.
pub(crate) enum CandidateCoords<'a> {
    Vector(&'a VectorCoords),
    List(&'a [Value]),
}

pub(crate) fn value_coords(value: &Value) -> Option<CandidateCoords<'_>> {
    match value {
        Value::Vector { coords, .. } => Some(CandidateCoords::Vector(coords)),
        Value::List(values) => Some(CandidateCoords::List(values)),
        _ => None,
    }
}

impl CandidateCoords<'_> {
    pub(crate) fn len(&self) -> usize {
        match self {
            CandidateCoords::Vector(coords) => coords.len(),
            CandidateCoords::List(values) => values.len(),
        }
    }

    /// The coordinates as one `f64` list — the packed family's own
    /// widening, or the list's fallible `value_coord` walk (the same
    /// skip contract the scan applies). The query side's one conversion.
    pub(crate) fn to_f64_vec(&self) -> Option<Vec<f64>> {
        match self {
            CandidateCoords::Vector(coords) => Some(coords.to_f64_vec()),
            CandidateCoords::List(values) => values.iter().map(value_coord).collect(),
        }
    }

    /// The `i`th coordinate as `f64` — the one uniform fallible read over
    /// both sources: a packed `VECTOR`'s coordinates are finite numbers by
    /// construction (infallible), a plain list's entries take the scan's
    /// own `value_coord` skip contract.
    pub(crate) fn coord_f64(&self, i: usize) -> Option<f64> {
        match self {
            // Bounds-checked: the `Option` signature is honest, never a
            // panic behind it.
            CandidateCoords::Vector(coords) => (i < coords.len()).then(|| coords.coord_f64(i)),
            CandidateCoords::List(values) => values.get(i).and_then(value_coord),
        }
    }

    /// The scan score over either source — the one dispatch, through the
    /// per-source kernel twins.
    pub(crate) fn score(&self, metric: StorableMetric, query: &PreparedQuery<'_>) -> Option<f64> {
        match self {
            CandidateCoords::Vector(coords) => similarity_coords(metric, query, coords),
            CandidateCoords::List(values) => similarity_values(metric, query, values),
        }
    }
}

/// The query's L2 norm — a per-search constant hoisted out of the scan
/// (ADR-0256). Computed by the same unrolled kernel the per-candidate
/// cosine uses, so the norm is bit-consistent within one search.
fn query_norm(query: &[f64]) -> f64 {
    dot_unrolled(query, query).sqrt()
}

/// The per-search query facts, built once (stellar round 2, std-3): the
/// coordinates, their norm, and the all-zero guard travel together as
/// one type, so no caller can pass a bool that contradicts the slice.
/// (The zero guard is the exact `all(|v| *v == 0.0)` — denormal
/// underflow can zero the norm of a nonzero query, so the norm must not
/// derive the guard.)
pub(crate) struct PreparedQuery<'a> {
    coords: &'a [f64],
    norm: f64,
    zero: bool,
}

impl PreparedQuery<'_> {
    pub(crate) fn prepare(query: &[f64]) -> PreparedQuery<'_> {
        PreparedQuery {
            coords: query,
            norm: query_norm(query),
            zero: query.iter().all(|value| *value == 0.0),
        }
    }

    /// The query's coordinates.
    pub(crate) fn coords(&self) -> &[f64] {
        self.coords
    }

    /// Whether the query is all zeros (a zero query has no cosine).
    pub(crate) fn is_zero(&self) -> bool {
        self.zero
    }

    /// The query's dimension: the one spelling of the length every scan's
    /// length guard and the packed rows' dimension derive from (ADR-0705).
    pub(crate) fn dimension(&self) -> usize {
        self.coords.len()
    }
}

#[cfg(test)]
mod tests;
