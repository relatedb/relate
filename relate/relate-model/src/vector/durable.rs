//! The durable byte codec of a packed vector (ADR-0735): one
//! family-tagged little-endian buffer, base64 as the JSON spelling and
//! nothing more. The family names the width actually held, never the
//! declared kind — the `Int` family is legal under every float kind at full
//! `i64` range, so a width chosen by kind would corrupt it.
//!
//! Both durable JSON codecs (the tagged WAL/checkpoint form in
//! `relate-core` and the `__type` form in [`crate::serde_value`]) call
//! [`VectorCoords::to_durable`] / [`decode_durable`], so a family's bytes
//! are defined here and nowhere else.

use std::fmt;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;

use crate::value::VectorCoordKind;
use crate::vector::coords::VectorCoords;
use crate::vector::family::VectorFamily;

/// The FP8 tags reserved in the tag space; decoders refuse them until a
/// decision enables them.
const RESERVED_FP8_TAGS: [&str; 2] = ["e4m3", "e5m2"];

/// Parse a family wire tag. A reserved FP8 tag and an unknown tag are
/// distinct typed errors, never a fabricated family.
fn family_from_tag(tag: &str) -> Result<VectorFamily, DurableError> {
    if let Some(family) = VectorFamily::ALL.into_iter().find(|f| f.tag() == tag) {
        Ok(family)
    } else if RESERVED_FP8_TAGS.contains(&tag) {
        Err(DurableError::ReservedFamily(tag.to_owned()))
    } else {
        Err(DurableError::UnknownFamily(tag.to_owned()))
    }
}

/// Why a durable vector buffer did not decode. The variant carries the
/// cause, so a caller attaches its own field path (`$.fam`, `$.dim`,
/// `$.b`) without parsing text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DurableError {
    /// A family tag this build does not know.
    UnknownFamily(String),
    /// An FP8 tag: reserved in the tag space, not enabled.
    ReservedFamily(String),
    /// The buffer text is not base64.
    NotBase64(String),
    /// The decoded payload is not `dim` whole coordinates of the family.
    Length {
        family: &'static str,
        dim: usize,
        bytes: usize,
        width: usize,
    },
    /// The buffer's family cannot be held under the declared kind (an `f32`
    /// buffer under FLOAT, say).
    FamilyMismatch {
        family: &'static str,
        kind: &'static str,
    },
    /// A coordinate violates the canonical vector invariant for the
    /// declared kind (exactness, range, finiteness).
    Invalid(String),
}

impl fmt::Display for DurableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DurableError::UnknownFamily(tag) => write!(f, "unknown vector family {tag:?}"),
            DurableError::ReservedFamily(tag) => {
                write!(f, "vector family {tag:?} is reserved and not enabled")
            }
            DurableError::NotBase64(why) => write!(f, "vector buffer is not base64: {why}"),
            DurableError::Length {
                family,
                dim,
                bytes,
                width,
            } => write!(
                f,
                "vector buffer is {bytes} bytes, not {dim} {family} coordinates of {width} bytes"
            ),
            DurableError::FamilyMismatch { family, kind } => write!(
                f,
                "vector coordinate family {family} does not match kind {kind}"
            ),
            DurableError::Invalid(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for DurableError {}

impl VectorCoords {
    /// The buffer's little-endian bytes, `len × family width`. The
    /// `Arc<[f32]>` is never reinterpreted (native endianness, alignment):
    /// each element is written explicitly.
    fn to_le_bytes_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len() * self.family().width());
        match self {
            VectorCoords::F32(xs) => xs
                .iter()
                .for_each(|x| out.extend_from_slice(&x.to_le_bytes())),
            VectorCoords::F64(xs) => xs
                .iter()
                .for_each(|x| out.extend_from_slice(&x.to_le_bytes())),
            VectorCoords::Int(xs) => xs
                .iter()
                .for_each(|x| out.extend_from_slice(&x.to_le_bytes())),
        }
        out
    }

    /// The durable pair: the family's wire tag and the base64 of its
    /// little-endian bytes.
    pub fn to_durable(&self) -> (&'static str, String) {
        (self.family().tag(), STANDARD.encode(self.to_le_bytes_vec()))
    }
}

/// Decode a durable `(family, dim, base64)` triple under the declared
/// `kind`. Every malformed shape is a typed [`DurableError`] — not
/// base64, a payload that is not `dim` whole coordinates of the family, a
/// coordinate the kind cannot hold, a non-finite coordinate — never a
/// fabricated value. The half-width families widen exactly into the `F32`
/// buffer.
pub fn decode_durable(
    kind: VectorCoordKind,
    family: &str,
    dim: usize,
    b64: &str,
) -> Result<VectorCoords, DurableError> {
    let family = family_from_tag(family)?;
    let bytes = STANDARD
        .decode(b64)
        .map_err(|e| DurableError::NotBase64(e.to_string()))?;
    let width = family.width();
    if dim.checked_mul(width) != Some(bytes.len()) {
        return Err(DurableError::Length {
            family: family.tag(),
            dim,
            bytes: bytes.len(),
            width,
        });
    }
    let coords = match family {
        VectorFamily::F32 => VectorCoords::from_f32(chunks::<4, f32>(&bytes, f32::from_le_bytes)),
        VectorFamily::F64 => VectorCoords::from_f64(chunks::<8, f64>(&bytes, f64::from_le_bytes)),
        VectorFamily::I64 => VectorCoords::from_int(chunks::<8, i64>(&bytes, i64::from_le_bytes)),
        VectorFamily::F16 => VectorCoords::from_f32(chunks::<2, f32>(&bytes, |b| {
            crate::vector::float16::f16_bits_to_f32(u16::from_le_bytes(b))
        })),
        VectorFamily::Bf16 => VectorCoords::from_f32(chunks::<2, f32>(&bytes, |b| {
            f32::from_bits(u32::from(u16::from_le_bytes(b)) << 16)
        })),
    };
    // The family/kind pairing is its own verdict (the caller blames the
    // family tag); the canonical invariant then checks every coordinate
    // (exactness, range, finiteness) exactly as for every other decode, so
    // a crafted buffer fails closed here instead of reaching the asserting
    // constructor.
    if !coords.family_pairs_with(kind) {
        return Err(DurableError::FamilyMismatch {
            family: family.tag(),
            kind: kind.canonical_name(),
        });
    }
    coords
        .invariant_violation(kind)
        .map_err(DurableError::Invalid)?;
    Ok(coords)
}

fn chunks<const N: usize, T>(bytes: &[u8], read: impl Fn([u8; N]) -> T) -> Vec<T> {
    // The caller checked `bytes.len() == dim * N`, so there is no remainder.
    let (chunks, rest) = bytes.as_chunks::<N>();
    debug_assert!(rest.is_empty());
    chunks.iter().map(|c| read(*c)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;

    fn b64(bytes: &[u8]) -> String {
        STANDARD.encode(bytes)
    }

    fn round_trip(kind: VectorCoordKind, coords: &VectorCoords) -> VectorCoords {
        let (family, text) = coords.to_durable();
        // Padded base64 of the buffer: 4 characters per 3 bytes.
        assert_eq!(
            text.len(),
            (coords.len() * coords.family().width()).div_ceil(3) * 4
        );
        decode_durable(kind, family, coords.len(), &text).unwrap()
    }

    #[test]
    fn every_written_family_round_trips_exactly() {
        let f32s = VectorCoords::from_f32(vec![0.5f32, -1.25, 3.0e-3, f32::MAX]);
        let f64s = VectorCoords::from_f64(vec![0.1f64, -2.5e300, f64::MIN_POSITIVE]);
        let ints = VectorCoords::from_int(vec![-3i64, 0, 127]);
        for (kind, coords, family) in [
            (VectorCoordKind::Float32, &f32s, VectorFamily::F32),
            (VectorCoordKind::Float64, &f64s, VectorFamily::F64),
            (VectorCoordKind::Int8, &ints, VectorFamily::I64),
        ] {
            assert_eq!(coords.family(), family);
            let back = round_trip(kind, coords);
            // Bit-exact, not merely numerically equal.
            assert_eq!(back.to_le_bytes_vec(), coords.to_le_bytes_vec());
            assert_eq!(&back, coords);
        }
    }

    #[test]
    fn the_int_family_survives_under_a_float_kind_at_full_range() {
        // A width chosen by kind (f32 for FLOAT32) would corrupt these.
        for n in [(1i64 << 53) + 1, i64::MAX, i64::MIN, -1] {
            let ints = VectorCoords::from_int(vec![n]);
            let back = round_trip(VectorCoordKind::Float32, &ints);
            assert!(matches!(back, VectorCoords::Int(ref xs) if xs[..] == [n]));
        }
    }

    #[test]
    fn the_empty_vector_round_trips_in_its_kinds_family() {
        for (kind, coords) in [
            (
                VectorCoordKind::Float32,
                VectorCoords::from_f32(Vec::<f32>::new()),
            ),
            (
                VectorCoordKind::Float64,
                VectorCoords::from_f64(Vec::<f64>::new()),
            ),
            (
                VectorCoordKind::Int32,
                VectorCoords::from_int(Vec::<i64>::new()),
            ),
        ] {
            assert_eq!(round_trip(kind, &coords).len(), 0);
        }
    }

    #[test]
    fn the_reserved_half_width_tags_decode_by_exact_bit_pattern() {
        // binary16: 1.0 = 0x3c00, -2.5 = 0xc100, smallest subnormal 0x0001.
        let f16 = [0x3c00u16, 0xc100, 0x0001]
            .iter()
            .flat_map(|h| h.to_le_bytes())
            .collect::<Vec<u8>>();
        let got = decode_durable(VectorCoordKind::Float16, "f16", 3, &b64(&f16)).unwrap();
        let VectorCoords::F32(xs) = got else {
            panic!("half widths land in the f32 buffer")
        };
        assert_eq!(xs[0], 1.0);
        assert_eq!(xs[1], -2.5);
        assert_eq!(xs[2], 2.0f32.powi(-24));
        // bfloat16 is the top half of the binary32 pattern: 1.0 = 0x3f80.
        let bf16 = [0x3f80u16, 0xc020]
            .iter()
            .flat_map(|h| h.to_le_bytes())
            .collect::<Vec<u8>>();
        let got = decode_durable(VectorCoordKind::BFloat16, "bf16", 2, &b64(&bf16)).unwrap();
        let VectorCoords::F32(xs) = got else {
            panic!("half widths land in the f32 buffer")
        };
        assert_eq!(&xs[..], &[1.0f32, -2.5]);
    }

    #[test]
    fn malformed_buffers_are_typed_errors_never_values() {
        let f32_two = b64(&[0u8; 8]);
        let length = |family: &'static str, dim, bytes, width| DurableError::Length {
            family,
            dim,
            bytes,
            width,
        };
        let decode = |family: &str, dim, text: &str| {
            decode_durable(VectorCoordKind::Float32, family, dim, text).unwrap_err()
        };
        assert!(matches!(
            decode("f32", 2, "!!not base64!!"),
            DurableError::NotBase64(_)
        ));
        // Truncated / odd length, a dimension that is too large and too small.
        assert_eq!(decode("f32", 2, &b64(&[0u8; 7])), length("f32", 2, 7, 4));
        assert_eq!(decode("f32", 3, &f32_two), length("f32", 3, 8, 4));
        assert_eq!(decode("f32", 1, &f32_two), length("f32", 1, 8, 4));
        // FP8 is refused; an unknown tag is a different error.
        for tag in ["e4m3", "e5m2"] {
            assert_eq!(
                decode(tag, 8, &b64(&[0u8; 8])),
                DurableError::ReservedFamily(tag.to_owned())
            );
        }
        assert_eq!(
            decode("f128", 1, &b64(&[0u8; 16])),
            DurableError::UnknownFamily("f128".to_owned())
        );
    }

    #[test]
    fn non_finite_and_mismatched_buffers_fail_closed() {
        let invalid = |kind, family, dim, text: &str| match decode_durable(kind, family, dim, text)
            .unwrap_err()
        {
            DurableError::Invalid(message) => message,
            other => panic!("expected the invariant error, got {other:?}"),
        };
        for text in [
            b64(&f32::NAN.to_le_bytes()),
            b64(&f32::INFINITY.to_le_bytes()),
        ] {
            assert!(invalid(VectorCoordKind::Float32, "f32", 1, &text).contains("non-finite"));
        }
        // An f32 buffer under FLOAT (f64) is a family mismatch, its own variant.
        let one = b64(&1.0f32.to_le_bytes());
        assert_eq!(
            decode_durable(VectorCoordKind::Float64, "f32", 1, &one).unwrap_err(),
            DurableError::FamilyMismatch {
                family: "f32",
                kind: "FLOAT"
            }
        );
        // An i64 coordinate outside an integer kind's range.
        let big = b64(&300i64.to_le_bytes());
        assert!(invalid(VectorCoordKind::Int8, "i64", 1, &big).contains("out of"));
    }

    #[test]
    fn the_tag_table_is_one_spelling() {
        for family in VectorFamily::ALL {
            assert_eq!(family_from_tag(family.tag()), Ok(family));
        }
        // `ALL` lists every variant exactly once: the exhaustive match below
        // fails to compile when a variant is added until it is numbered
        // here, and the sorted numbers must be 0..N.
        let number = |f: VectorFamily| match f {
            VectorFamily::F32 => 0,
            VectorFamily::F64 => 1,
            VectorFamily::I64 => 2,
            VectorFamily::F16 => 3,
            VectorFamily::Bf16 => 4,
        };
        let mut seen: Vec<usize> = VectorFamily::ALL.into_iter().map(number).collect();
        seen.sort_unstable();
        assert_eq!(seen, [0, 1, 2, 3, 4]);
    }
}
