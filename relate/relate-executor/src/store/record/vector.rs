//! The packed vector payload (ADR-0909): a vector is stored as its durable
//! little-endian coordinate bytes behind a two-byte head, so reading one
//! back is a bounded copy into the coordinate buffer rather than a JSON
//! parse. Layout: kind code, family code, the dimension as a varint, then
//! `dim x family width` coordinate bytes.

use relate_core::{Error, Result, Value};
use relate_model::{VectorCoordKind, VectorCoords, VectorFamily};

use super::encode::put_varint;

/// Every coordinate kind; a kind's code is its position here.
const KINDS: [VectorCoordKind; 8] = [
    VectorCoordKind::Int8,
    VectorCoordKind::Int16,
    VectorCoordKind::Int32,
    VectorCoordKind::Int64,
    VectorCoordKind::Float16,
    VectorCoordKind::BFloat16,
    VectorCoordKind::Float32,
    VectorCoordKind::Float64,
];

/// Append the payload body of a vector value.
pub(super) fn put_vector(out: &mut Vec<u8>, kind: VectorCoordKind, coords: &VectorCoords) {
    let kind_code = KINDS
        .iter()
        .position(|k| *k == kind)
        .expect("KINDS lists every coordinate kind");
    let family = coords.family();
    let family_code = VectorFamily::ALL
        .iter()
        .position(|f| *f == family)
        .expect("VectorFamily::ALL lists every family");
    out.push(kind_code as u8);
    out.push(family_code as u8);
    put_varint(out, coords.len() as u64);
    coords.write_durable_bytes(out);
}

/// A vector payload body split into its parts, checked: the typed
/// corruption a body that `put_vector` could not have written reports (an
/// unknown kind or family code, a truncated head, or a declared dimension
/// that disagrees with the coordinate bytes).
struct Parts<'a> {
    kind: VectorCoordKind,
    family: VectorFamily,
    dim: usize,
    bytes: &'a [u8],
}

fn parts(body: &[u8]) -> Result<Parts<'_>> {
    let corrupt = |what: &str| Error::internal(format!("a record vector is corrupt: {what}"));
    let (&kind_code, rest) = body.split_first().ok_or_else(|| corrupt("empty body"))?;
    let (&family_code, rest) = rest
        .split_first()
        .ok_or_else(|| corrupt("missing family code"))?;
    let kind = *KINDS
        .get(usize::from(kind_code))
        .ok_or_else(|| corrupt("unknown kind code"))?;
    let family = *VectorFamily::ALL
        .get(usize::from(family_code))
        .ok_or_else(|| corrupt("unknown family code"))?;
    if !family.pairs_with(kind) {
        return Err(corrupt("family does not pair with the kind"));
    }
    let (dim, bytes) = split_varint(rest).ok_or_else(|| corrupt("truncated dimension"))?;
    let dim = usize::try_from(dim).map_err(|_| corrupt("dimension out of range"))?;
    if dim.checked_mul(family.width()) != Some(bytes.len()) {
        return Err(corrupt("dimension disagrees with the coordinate bytes"));
    }
    Ok(Parts {
        kind,
        family,
        dim,
        bytes,
    })
}

/// The value a vector payload body holds.
pub(super) fn read_vector(body: &[u8]) -> Result<Value> {
    let Parts {
        kind,
        family,
        bytes,
        ..
    } = parts(body)?;
    // Written by `put_vector` from a conforming vector: no validation walk.
    let coords = VectorCoords::from_trusted_le_bytes(family, bytes);
    Ok(Value::vector_trusted(kind, coords))
}

/// The dimension a vector payload body declares, read without building the
/// value; a corrupt body is the same typed error as [`read_vector`].
pub(super) fn vector_dim(body: &[u8]) -> Result<usize> {
    parts(body).map(|p| p.dim)
}

/// The leading varint of `buf` and the bytes after it, `None` when the
/// buffer ends before the varint does or the value does not fit a `u64`
/// (more than ten bytes, or a tenth byte above 1).
pub(super) fn split_varint(buf: &[u8]) -> Option<(u64, &[u8])> {
    let mut n = 0u64;
    for (i, &b) in buf.iter().take(10).enumerate() {
        let low = u64::from(b & 0x7f);
        // The tenth byte carries only bit 63: anything above 1 would be
        // shifted out of the word.
        if i == 9 && low > 1 {
            return None;
        }
        n |= low << (7 * i);
        if b < 0x80 {
            return Some((n, &buf[i + 1..]));
        }
    }
    None
}
