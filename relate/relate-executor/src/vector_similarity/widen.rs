//! The FLOAT16 hardware block widening the packed score kernel optionally runs
//! (ADR-0706's packed kernel). Eight binary16 patterns become eight `f32`
//! values per step through the host's conversion — ARM NEON `fcvtl` on
//! aarch64, x86-64 F16C `vcvtph2ps` — instead of the scalar model decode
//! (`relate_model`'s `f16_bits_to_f32`), whose subnormal normalisation is a
//! data-dependent loop the vectoriser cannot lift.
//!
//! This module is compiled only where a block conversion exists (`x86_64`,
//! `aarch64`); every other target keeps the scalar decode and never sees it.
//! [`capability`] resolves the host's support once for the process and hands
//! back a [`F16Widen`] whose safe `block` method carries the `unsafe` — so a
//! caller never pairs a probe result with its own `unsafe` block, the
//! `vector_popcount::AndPopcount` shape.
//!
//! Every finite binary16 — subnormals included — converts exactly, so a
//! hardware score is bit-identical to the scalar decode's. A NaN or infinity
//! pattern (which `relate_model::VectorCoords` construction refuses to store)
//! widens to the same special, and the score's NaN-ness agrees. No target CPU
//! is raised: an x86 `target_feature` function compiles wider code only inside
//! itself, and its caller enters it only through a resolved [`F16Widen`], so
//! the x86-64 baseline build — and its qemu ISA gate — never executes an
//! above-baseline instruction.

use std::sync::OnceLock;

use crate::vector_config::StorableMetric;

use super::{
    cosine_from_parts, f16_bits_to_f32, score_packed, similarity_packed, PackedLanes, PreparedQuery,
};

/// The resolved FLOAT16 block-widen capability. `Copy`, so a caller holds it
/// by value; its safe `block` method keeps the `unsafe` inside this module.
#[derive(Clone, Copy, Debug)]
pub(super) struct F16Widen(());

impl F16Widen {
    fn detect() -> Option<Self> {
        #[cfg(target_arch = "x86_64")]
        {
            // The kernel is compiled for `avx,f16c`, and F16C is an AVX
            // extension: a VM can expose F16C without usable YMM state, so
            // both features must be present. The `avx` probe already checks
            // the OS's XSAVE/YMM support.
            (std::arch::is_x86_feature_detected!("avx")
                && std::arch::is_x86_feature_detected!("f16c"))
            .then_some(Self(()))
        }
        #[cfg(target_arch = "aarch64")]
        {
            // NEON, which carries `fcvtl`, is part of the aarch64 baseline.
            Some(Self(()))
        }
    }

    /// Eight patterns to eight `f32` values — one block of the hardware
    /// kernel's hot loop.
    #[inline(always)]
    pub(super) fn block(self, raw: &[u16; 8]) -> [f32; 8] {
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: `detect` required AVX and F16C.
            unsafe { f16_block_x86(raw) }
        }
        #[cfg(target_arch = "aarch64")]
        {
            f16_block_neon(raw)
        }
    }
}

/// The process's resolved capability, probed once (a CPU capability is not
/// per-query) and cached. `None` on an x86-64 host without AVX/F16C.
pub(super) fn capability() -> Option<F16Widen> {
    static CAPABILITY: OnceLock<Option<F16Widen>> = OnceLock::new();
    *CAPABILITY.get_or_init(F16Widen::detect)
}

/// A FLOAT16 row scored through the hardware block widen `widen`.
struct BlockRow<'a> {
    row: &'a [u16],
    widen: F16Widen,
}

impl PackedLanes for BlockRow<'_> {
    fn len(&self) -> usize {
        self.row.len()
    }

    fn cosine_raw(&self, query: &PreparedQuery<'_>) -> Option<f64> {
        let (dot, norm_sq) = cosine_lanes_block(query.coords, self.row, self.widen);
        (norm_sq != 0.0).then(|| cosine_from_parts(dot, norm_sq, query.norm))
    }

    fn euclidean_raw(&self, query: &PreparedQuery<'_>) -> Option<f64> {
        Some(euclidean_squared_lanes_block(
            query.coords,
            self.row,
            self.widen,
        ))
    }
}

/// The scan score of one FLOAT16 row: the hardware block kernel when the host
/// has the conversion ([`capability`]), the exact model decode otherwise. One
/// named home for the family's tier decision, so the `similarity_coords` arm is
/// a single delegation.
pub(super) fn similarity_f16(
    metric: StorableMetric,
    query: &PreparedQuery<'_>,
    bits: &[u16],
) -> Option<f64> {
    match capability() {
        Some(widen) => similarity_f16_block(metric, query, bits, widen),
        None => similarity_packed(metric, query, bits, f16_bits_to_f32),
    }
}

/// [`similarity_f16`] through the hardware block widen the caller resolved.
/// The block kernel sits beside the fused per-element one because the block
/// interface (a materialized `[f32; 8]`) costs the scalar families ~10% by
/// breaking the decode/accumulate fusion, while the hardware conversion needs
/// it. `pub(super)` so the timing harness can measure the two tiers.
pub(super) fn similarity_f16_block(
    metric: StorableMetric,
    query: &PreparedQuery<'_>,
    bits: &[u16],
    widen: F16Widen,
) -> Option<f64> {
    score_packed(metric, query, &BlockRow { row: bits, widen })
}

/// [`cosine_lanes_packed`](super::cosine_lanes_packed) over a FLOAT16 row
/// widened eight coordinates at a time by the hardware conversion, in the same
/// eight-lane order. The caller guarantees `query.len() == row.len()`.
fn cosine_lanes_block(query: &[f64], row: &[u16], widen: F16Widen) -> (f64, f64) {
    let mut dot = [0.0f64; 8];
    let mut norm = [0.0f64; 8];
    let (q_blocks, q_tail) = query.as_chunks::<8>();
    let (r_blocks, r_tail) = row.as_chunks::<8>();
    for (qc, rc) in q_blocks.iter().zip(r_blocks) {
        let cs = widen.block(rc);
        for lane in 0..8 {
            let c = f64::from(cs[lane]);
            dot[lane] += qc[lane] * c;
            norm[lane] += c * c;
        }
    }
    let mut dot_sum: f64 = dot.iter().sum();
    let mut norm_sum: f64 = norm.iter().sum();
    for (&qv, &c) in q_tail.iter().zip(r_tail) {
        let c = f64::from(f16_bits_to_f32(c));
        dot_sum += qv * c;
        norm_sum += c * c;
    }
    (dot_sum, norm_sum)
}

/// [`cosine_lanes_block`]'s squared-euclidean twin (the same lanes and order).
fn euclidean_squared_lanes_block(query: &[f64], row: &[u16], widen: F16Widen) -> f64 {
    let mut dist = [0.0f64; 8];
    let (q_blocks, q_tail) = query.as_chunks::<8>();
    let (r_blocks, r_tail) = row.as_chunks::<8>();
    for (qc, rc) in q_blocks.iter().zip(r_blocks) {
        let cs = widen.block(rc);
        for lane in 0..8 {
            let d = qc[lane] - f64::from(cs[lane]);
            dist[lane] += d * d;
        }
    }
    let mut sum: f64 = dist.iter().sum();
    for (&qv, &c) in q_tail.iter().zip(r_tail) {
        let d = qv - f64::from(f16_bits_to_f32(c));
        sum += d * d;
    }
    sum
}

/// x86-64 AVX+F16C: eight patterns to eight `f32` in one `vcvtph2ps`.
///
/// # Safety
/// The host must support AVX and F16C ([`F16Widen::detect`] verified both).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx,f16c")]
unsafe fn f16_block_x86(raw: &[u16; 8]) -> [f32; 8] {
    use std::arch::x86_64::*;
    let patterns = _mm_loadu_si128(raw.as_ptr().cast::<__m128i>());
    let widened = _mm256_cvtph_ps(patterns);
    let mut out = [0.0f32; 8];
    _mm256_storeu_ps(out.as_mut_ptr(), widened);
    out
}

/// aarch64 NEON: eight patterns to two `f32x4` vectors (`fcvtl` carries
/// binary16 → binary32, subnormals included).
#[cfg(target_arch = "aarch64")]
fn f16_block_neon(raw: &[u16; 8]) -> [f32; 8] {
    use std::arch::aarch64::*;
    let mut out = [0.0f32; 8];
    // SAFETY: NEON is baseline on aarch64; the load reads eight in-bounds `u16`
    // and the two stores write eight `f32`.
    unsafe {
        let patterns = vld1q_u16(raw.as_ptr());
        let halves = vreinterpretq_f16_u16(patterns);
        vst1q_f32(out.as_mut_ptr(), vcvt_f32_f16(vget_low_f16(halves)));
        vst1q_f32(out.as_mut_ptr().add(4), vcvt_f32_f16(vget_high_f16(halves)));
    }
    out
}
