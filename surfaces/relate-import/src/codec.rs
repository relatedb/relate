//! The spilled property-value codec: how a [`Value`] is laid out in the
//! append-only property spill and read back (ADR-0724). Tags 0-4 are the
//! scalars and lists; the temporal and vector tags follow. Decoding is total:
//! a truncated or unknown record is `None`, never a panic.

use std::sync::Arc;

use relate_core::temporal::{datetime_from_epoch, Temporal};
use relate_core::{Value, VectorCoordKind};
use relate_model::{Coord, VectorCoords};

/// An id, count or record length that the spill format stores in 32 bits.
/// Exceeding it means a single value or table past 4 GiB entries: refuse
/// loudly instead of wrapping.
pub(crate) fn to_u32(n: usize) -> u32 {
    u32::try_from(n).expect("spill format stores ids and lengths in 32 bits")
}

/// Spilled temporal tags (after the five scalar tags 0-4).
const TAG_DATE: u8 = 5;
const TAG_LOCAL_DATETIME: u8 = 6;
const TAG_DATETIME: u8 = 7;
/// A vector: kind index, dimension, then the packed coordinates.
const TAG_VECTOR: u8 = 8;

/// The kind byte of a spilled vector: one exhaustive match each way, so a
/// new coordinate kind fails to compile here instead of at a spill.
fn vector_kind_code(kind: VectorCoordKind) -> u8 {
    match kind {
        VectorCoordKind::Int8 => 0,
        VectorCoordKind::Int16 => 1,
        VectorCoordKind::Int32 => 2,
        VectorCoordKind::Int64 => 3,
        VectorCoordKind::Float16 => 4,
        VectorCoordKind::BFloat16 => 5,
        VectorCoordKind::Float32 => 6,
        VectorCoordKind::Float64 => 7,
    }
}

fn vector_kind_from_code(code: u8) -> Option<VectorCoordKind> {
    Some(match code {
        0 => VectorCoordKind::Int8,
        1 => VectorCoordKind::Int16,
        2 => VectorCoordKind::Int32,
        3 => VectorCoordKind::Int64,
        4 => VectorCoordKind::Float16,
        5 => VectorCoordKind::BFloat16,
        6 => VectorCoordKind::Float32,
        7 => VectorCoordKind::Float64,
        _ => return None,
    })
}

pub(crate) fn encode(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Int(i) => {
            out.push(0);
            out.extend_from_slice(&i.to_le_bytes());
        }
        Value::Float(f) => {
            out.push(1);
            out.extend_from_slice(&f.to_le_bytes());
        }
        Value::Bool(b) => {
            out.push(2);
            out.push(u8::from(*b));
        }
        Value::String(s) => {
            out.push(3);
            out.extend_from_slice(&(to_u32(s.len())).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        Value::List(items) => {
            out.push(4);
            out.extend_from_slice(&(to_u32(items.len())).to_le_bytes());
            for item in items.iter() {
                encode(item, out);
            }
        }
        Value::Temporal(t) => {
            // tag, epoch seconds, nanos, and for an instant its offset
            // (header `storable` admits only these three forms)
            let (tag, at, offset) = match t {
                Temporal::Date(d) => (
                    TAG_DATE,
                    d.and_hms_opt(0, 0, 0).expect("midnight exists"),
                    0,
                ),
                Temporal::LocalDateTime(n) => (TAG_LOCAL_DATETIME, *n, 0),
                Temporal::DateTime { utc, offset, .. } => (TAG_DATETIME, *utc, *offset),
                other => unreachable!("header.rs storable refuses {other:?}"),
            };
            let at = at.and_utc();
            out.push(tag);
            out.extend_from_slice(&at.timestamp().to_le_bytes());
            out.extend_from_slice(&at.timestamp_subsec_nanos().to_le_bytes());
            if tag == TAG_DATETIME {
                out.extend_from_slice(&offset.to_le_bytes());
            }
        }
        Value::Vector { coord, coords } => {
            out.push(TAG_VECTOR);
            out.push(vector_kind_code(*coord));
            out.extend_from_slice(&(to_u32(coords.len())).to_le_bytes());
            match coords {
                VectorCoords::F32(v) => v
                    .iter()
                    .for_each(|c| out.extend_from_slice(&c.to_le_bytes())),
                VectorCoords::F64(v) => v
                    .iter()
                    .for_each(|c| out.extend_from_slice(&c.to_le_bytes())),
                VectorCoords::Int(v) => v
                    .iter()
                    .for_each(|c| out.extend_from_slice(&c.to_le_bytes())),
            }
        }
        // The importer produces only the kinds above (header.rs).
        other => unreachable!("the importer never builds {other:?}"),
    }
}

/// A bounds-checked reader over one spilled property record: a truncated
/// record is `None` in every arm, never a panic.
pub(crate) struct Cursor<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(b: &'a [u8]) -> Self {
        Self { b, at: 0 }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let out = self.b.get(self.at..end)?;
        self.at = end;
        Some(out)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    pub(crate) fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

pub(crate) fn decode(c: &mut Cursor<'_>) -> Option<Value> {
    Some(match c.u8()? {
        0 => Value::Int(c.i64()?),
        1 => Value::Float(f64::from_bits(c.i64()? as u64)),
        2 => Value::Bool(c.u8()? != 0),
        3 => {
            let n = c.u32()? as usize;
            Value::String(Arc::from(std::str::from_utf8(c.take(n)?).ok()?))
        }
        4 => {
            let n = c.u32()? as usize;
            let mut items = Vec::with_capacity(n.min(1 << 16));
            for _ in 0..n {
                items.push(decode(c)?);
            }
            Value::List(Arc::new(items))
        }
        TAG_VECTOR => {
            let kind = vector_kind_from_code(c.u8()?)?;
            let n = c.u32()? as usize;
            // the byte width of one coordinate on the spill (see `encode`);
            // the count is checked against the bytes present before any
            // allocation, and the coordinates go through the engine's own
            // packing, so a corrupt record is `None`, never a panic
            enum Elem {
                I64,
                F32,
                F64,
            }
            let elem = if kind.is_integer() {
                Elem::I64
            } else if kind.is_f32_family() {
                Elem::F32
            } else {
                Elem::F64
            };
            let width = if matches!(elem, Elem::F32) { 4 } else { 8 };
            let body = c.take(n.checked_mul(width)?)?;
            let tokens = body.chunks_exact(width).map(|bytes| match elem {
                Elem::I64 => Coord::I(i64::from_le_bytes(bytes.try_into().expect("8 bytes"))),
                Elem::F32 => Coord::F(f64::from(f32::from_le_bytes(
                    bytes.try_into().expect("4 bytes"),
                ))),
                Elem::F64 => Coord::F(f64::from_le_bytes(bytes.try_into().expect("8 bytes"))),
            });
            Value::vector(kind, VectorCoords::from_coords(kind, tokens)?)
        }
        tag @ (TAG_DATE | TAG_LOCAL_DATETIME | TAG_DATETIME) => {
            let (secs, nanos) = (c.i64()?, c.u32()?);
            let Ok(Temporal::DateTime { utc, .. }) = datetime_from_epoch(secs, nanos.into()) else {
                return None;
            };
            Value::Temporal(match tag {
                TAG_DATE => Temporal::Date(utc.date()),
                TAG_LOCAL_DATETIME => Temporal::LocalDateTime(utc),
                _ => Temporal::DateTime {
                    utc,
                    offset: i32::from_le_bytes(c.take(4)?.try_into().ok()?),
                    zone: None,
                },
            })
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_corrupt_vector_record_decodes_to_none_not_a_panic() {
        let v = Value::vector(
            VectorCoordKind::Float32,
            VectorCoords::F32(Arc::from(vec![0.5f32, 0.25])),
        );
        let mut bytes = Vec::new();
        encode(&v, &mut bytes);
        assert_eq!(decode(&mut Cursor::new(&bytes)), Some(v));
        // a count larger than the bytes present, an unknown kind, a truncation
        let mut huge = bytes.clone();
        huge[2..6].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(&mut Cursor::new(&huge)).is_none());
        let mut kind = bytes.clone();
        kind[1] = 200;
        assert!(decode(&mut Cursor::new(&kind)).is_none());
        assert!(decode(&mut Cursor::new(&bytes[..bytes.len() - 1])).is_none());
    }
}
