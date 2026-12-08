//! Promoted vector columns in wide-column Parquet shards (ADR-0534 extension):
//! one Arrow `FixedSizeList` column per promoted vector property key, carrying
//! the declared coordinate kind in Arrow field metadata (`relate.value_type`)
//! and the stored family's packed element width on disk — zero JSON and zero
//! base64 on both write and open.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, FixedSizeBinaryArray, FixedSizeListArray, Float16Array, Float32Array,
    Float64Array, Int16Array, Int32Array, Int64Array, Int8Array, NullBufferBuilder,
};
use arrow::buffer::{Buffer, NullBuffer};
use arrow::datatypes::{ArrowPrimitiveType, DataType, Field, Float16Type};
use arrow::record_batch::RecordBatch;
use relate_core::{Error, Result, Value, VectorCoordKind};
use relate_model::{VectorCoords, VectorFamily};

type HalfF16 = <Float16Type as ArrowPrimitiveType>::Native;

/// The most coordinates a promoted vector column carries. Matches the
/// vector dimension domain (`1..=4096`, [`relate_model::VECTOR_DIMENSION_RANGE`]).
/// Empty vectors (`dim == 0`) and wider vectors stay in the residual column.
pub(crate) const MAX_PROMOTED_VECTOR_DIM: usize = 4096;

/// Arrow field-metadata key recording a promoted vector column's declared
/// coordinate kind — the same `relate.value_type` / `vector-v1:<CANONICAL>`
/// spelling `relate-arrow` emits.
pub(super) const RELATE_VALUE_TYPE_KEY: &str = "relate.value_type";
const VECTOR_VALUE_TYPE_PREFIX: &str = "vector-v1:";

/// The fixed shape of one promoted vector column: declared coordinate kind,
/// stored buffer family (ADR-0706, ADR-0735, ADR-0736), and fixed dimension.
///
/// Keying promotion on all three keeps the `Int` family legal under float kinds
/// at full `i64` range (ADR-0735) without coercing a value or widening a
/// half-width column: `(coord, family)` maps bijectively to `(metadata,
/// child DataType)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VectorColumn {
    pub(crate) coord: VectorCoordKind,
    pub(crate) family: VectorFamily,
    pub(crate) dim: u32,
}

impl VectorColumn {
    /// Classify a `Value::Vector` for column promotion. Returns `None` for
    /// empty vectors (`dim == 0`) or dimensions past [`MAX_PROMOTED_VECTOR_DIM`],
    /// which stay in the residual column.
    pub(super) fn of_vector(coord: VectorCoordKind, coords: &VectorCoords) -> Option<Self> {
        let len = coords.len();
        if len == 0 || len > MAX_PROMOTED_VECTOR_DIM {
            return None;
        }
        coords.invariant_violation(coord).ok()?;
        Self::child_type(coord, coords.family())?;
        Some(Self {
            coord,
            family: coords.family(),
            dim: len as u32,
        })
    }

    /// Arrow child element type for a valid `(coord, family)` pair.
    fn child_type(coord: VectorCoordKind, family: VectorFamily) -> Option<DataType> {
        match (coord, family) {
            (VectorCoordKind::Float32, VectorFamily::F32) => Some(DataType::Float32),
            (VectorCoordKind::Float64, VectorFamily::F64) => Some(DataType::Float64),
            (VectorCoordKind::Float16, VectorFamily::F16) => Some(DataType::Float16),
            (VectorCoordKind::BFloat16, VectorFamily::Bf16) => Some(DataType::FixedSizeBinary(2)),
            (VectorCoordKind::Int8, VectorFamily::I64) => Some(DataType::Int8),
            (VectorCoordKind::Int16, VectorFamily::I64) => Some(DataType::Int16),
            (VectorCoordKind::Int32, VectorFamily::I64) => Some(DataType::Int32),
            (
                VectorCoordKind::Int64
                | VectorCoordKind::Float16
                | VectorCoordKind::BFloat16
                | VectorCoordKind::Float32
                | VectorCoordKind::Float64,
                VectorFamily::I64,
            ) => Some(DataType::Int64),
            _ => None,
        }
    }

    /// Arrow child element type for `(coord, family)`, or `None` if the pair is invalid.
    pub(super) fn item_data_type(self) -> Option<DataType> {
        Self::child_type(self.coord, self.family)
    }

    /// Inverse of [`Self::item_data_type`]: the unique `VectorFamily` a
    /// `(coord, item_data_type)` pair names, or `None` for any off-shape field.
    fn family_for(coord: VectorCoordKind, item_type: &DataType) -> Option<VectorFamily> {
        VectorFamily::ALL
            .into_iter()
            .find(|&fam| Self::child_type(coord, fam).as_ref() == Some(item_type))
    }

    fn item_field(self) -> Result<Arc<Field>> {
        let dt = self.item_data_type().ok_or_else(|| {
            Error::storage(format!(
                "invalid promoted vector shape ({}, {:?})",
                self.coord.canonical_name(),
                self.family
            ))
        })?;
        Ok(Arc::new(Field::new("item", dt, false)))
    }

    /// The Arrow schema `Field` for this promoted vector column.
    pub(super) fn field(self, name: String) -> Field {
        let mut metadata = HashMap::with_capacity(1);
        metadata.insert(
            RELATE_VALUE_TYPE_KEY.to_owned(),
            format!("{VECTOR_VALUE_TYPE_PREFIX}{}", self.coord.canonical_name()),
        );
        let item = self
            .item_field()
            .unwrap_or_else(|e| panic!("invalid promoted vector column field: {e}"));
        Field::new(name, DataType::FixedSizeList(item, self.dim as i32), true)
            .with_metadata(metadata)
    }

    /// Recover a [`VectorColumn`] from an Arrow `Field` — the exact inverse of
    /// [`Self::field`]. Refuses missing/extra metadata, nullable items, out-of-
    /// range dimensions, or mismatched `(coord, child DataType)` pairs.
    pub(super) fn of_field(field: &Field) -> Option<Self> {
        if !field.is_nullable() {
            return None;
        }
        let DataType::FixedSizeList(item, size) = field.data_type() else {
            return None;
        };
        if *size <= 0 || (*size as usize) > MAX_PROMOTED_VECTOR_DIM {
            return None;
        }
        if item.name() != "item" || item.is_nullable() || !item.metadata().is_empty() {
            return None;
        }
        if field.metadata().len() != 1 {
            return None;
        }
        let marker = field.metadata().get(RELATE_VALUE_TYPE_KEY)?;
        let coord_name = marker.strip_prefix(VECTOR_VALUE_TYPE_PREFIX)?;
        let coord = VectorCoordKind::from_canonical_name(coord_name)?;
        let family = Self::family_for(coord, item.data_type())?;
        Some(Self {
            coord,
            family,
            dim: *size as u32,
        })
    }

    /// Decoded in-memory bytes of one non-null vector value, for the ADR-0086
    /// row envelope.
    pub(super) fn decoded_bytes(self) -> u64 {
        u64::from(self.dim) * (self.family.width() as u64)
    }

    /// An all-null `FixedSizeListArray` of `num_rows` rows whose child values
    /// are non-null zeroed placeholders — used by `adapt_copied_batch` when a
    /// carried vector column is absent from a copied source part. Plain
    /// `arrow::array::new_null_array` puts nulls in the child array, which
    /// violates `item.is_nullable() == false`.
    pub(super) fn null_array(self, num_rows: usize) -> Result<ArrayRef> {
        let dt = self.item_data_type().ok_or_else(|| {
            Error::storage(format!(
                "invalid promoted vector shape ({}, {:?})",
                self.coord.canonical_name(),
                self.family
            ))
        })?;
        let len = num_rows * self.dim as usize;
        let child: ArrayRef = match dt {
            DataType::Float32 => Arc::new(Float32Array::from(vec![0.0f32; len])),
            DataType::Float64 => Arc::new(Float64Array::from(vec![0.0f64; len])),
            DataType::Float16 => Arc::new(Float16Array::from(vec![HalfF16::from_bits(0); len])),
            DataType::FixedSizeBinary(2) => Arc::new(
                FixedSizeBinaryArray::try_new(2, Buffer::from_vec(vec![0u8; len * 2]), None)
                    .map_err(|e| Error::storage(e.to_string()))?,
            ),
            DataType::Int8 => Arc::new(Int8Array::from(vec![0i8; len])),
            DataType::Int16 => Arc::new(Int16Array::from(vec![0i16; len])),
            DataType::Int32 => Arc::new(Int32Array::from(vec![0i32; len])),
            DataType::Int64 => Arc::new(Int64Array::from(vec![0i64; len])),
            other => {
                return Err(Error::storage(format!(
                    "unexpected vector child type {other:?}"
                )))
            }
        };
        let nulls = NullBuffer::new_null(num_rows);
        Ok(Arc::new(FixedSizeListArray::new(
            self.item_field()?,
            self.dim as i32,
            child,
            Some(nulls),
        )))
    }
}

/// Flat contiguous builder for one promoted vector column across a row group.
pub(super) struct VectorBuilder {
    spec: VectorColumn,
    nulls: NullBufferBuilder,
    values: VectorValueBuf,
}

enum VectorValueBuf {
    F32(Vec<f32>),
    F64(Vec<f64>),
    F16(Vec<HalfF16>),
    Bf16(Vec<u8>),
    I8(Vec<i8>),
    I16(Vec<i16>),
    I32(Vec<i32>),
    I64(Vec<i64>),
}

impl VectorBuilder {
    pub(super) fn new(spec: VectorColumn, rows: usize) -> Result<Self> {
        let dt = spec.item_data_type().ok_or_else(|| {
            Error::storage(format!(
                "invalid promoted vector shape ({}, {:?})",
                spec.coord.canonical_name(),
                spec.family
            ))
        })?;
        let values = match dt {
            DataType::Float32 => VectorValueBuf::F32(Vec::new()),
            DataType::Float64 => VectorValueBuf::F64(Vec::new()),
            DataType::Float16 => VectorValueBuf::F16(Vec::new()),
            DataType::FixedSizeBinary(2) => VectorValueBuf::Bf16(Vec::new()),
            DataType::Int8 => VectorValueBuf::I8(Vec::new()),
            DataType::Int16 => VectorValueBuf::I16(Vec::new()),
            DataType::Int32 => VectorValueBuf::I32(Vec::new()),
            DataType::Int64 => VectorValueBuf::I64(Vec::new()),
            other => {
                return Err(Error::storage(format!(
                    "unexpected vector child type {other:?}"
                )))
            }
        };
        Ok(Self {
            spec,
            nulls: NullBufferBuilder::new(rows),
            values,
        })
    }

    pub(super) fn append_null(&mut self) {
        let dim = self.spec.dim as usize;
        match &mut self.values {
            VectorValueBuf::F32(v) => v.resize(v.len() + dim, 0.0),
            VectorValueBuf::F64(v) => v.resize(v.len() + dim, 0.0),
            VectorValueBuf::F16(v) => v.resize(v.len() + dim, HalfF16::from_bits(0)),
            VectorValueBuf::Bf16(v) => v.resize(v.len() + dim * 2, 0),
            VectorValueBuf::I8(v) => v.resize(v.len() + dim, 0),
            VectorValueBuf::I16(v) => v.resize(v.len() + dim, 0),
            VectorValueBuf::I32(v) => v.resize(v.len() + dim, 0),
            VectorValueBuf::I64(v) => v.resize(v.len() + dim, 0),
        }
        self.nulls.append_null();
    }

    /// Append a vector if it matches this column's exact `(coord, family, dim)`
    /// shape; otherwise append a null slot and return `false` so the caller
    /// routes the value into the residual column without coercion.
    pub(super) fn append_vector(&mut self, coord: VectorCoordKind, coords: &VectorCoords) -> bool {
        if coord != self.spec.coord
            || coords.family() != self.spec.family
            || coords.len() != self.spec.dim as usize
        {
            self.append_null();
            return false;
        }
        match (&mut self.values, coords) {
            (VectorValueBuf::F32(buf), VectorCoords::F32(xs)) => buf.extend_from_slice(xs),
            (VectorValueBuf::F64(buf), VectorCoords::F64(xs)) => buf.extend_from_slice(xs),
            (VectorValueBuf::F16(buf), VectorCoords::F16(xs)) => {
                buf.extend(xs.iter().map(|&b| HalfF16::from_bits(b)));
            }
            (VectorValueBuf::Bf16(buf), VectorCoords::Bf16(xs)) => {
                for &b in xs.iter() {
                    buf.extend_from_slice(&b.to_le_bytes());
                }
            }
            (VectorValueBuf::I8(buf), VectorCoords::Int(xs)) => {
                let start = buf.len();
                for &x in xs.iter() {
                    let Ok(v) = i8::try_from(x) else {
                        buf.truncate(start);
                        self.append_null();
                        return false;
                    };
                    buf.push(v);
                }
            }
            (VectorValueBuf::I16(buf), VectorCoords::Int(xs)) => {
                let start = buf.len();
                for &x in xs.iter() {
                    let Ok(v) = i16::try_from(x) else {
                        buf.truncate(start);
                        self.append_null();
                        return false;
                    };
                    buf.push(v);
                }
            }
            (VectorValueBuf::I32(buf), VectorCoords::Int(xs)) => {
                let start = buf.len();
                for &x in xs.iter() {
                    let Ok(v) = i32::try_from(x) else {
                        buf.truncate(start);
                        self.append_null();
                        return false;
                    };
                    buf.push(v);
                }
            }
            (VectorValueBuf::I64(buf), VectorCoords::Int(xs)) => buf.extend_from_slice(xs),
            _ => {
                self.append_null();
                return false;
            }
        }
        self.nulls.append_non_null();
        true
    }

    pub(super) fn finish(mut self) -> Result<ArrayRef> {
        let child: ArrayRef = match self.values {
            VectorValueBuf::F32(v) => Arc::new(Float32Array::from(v)),
            VectorValueBuf::F64(v) => Arc::new(Float64Array::from(v)),
            VectorValueBuf::F16(v) => Arc::new(Float16Array::from(v)),
            VectorValueBuf::Bf16(v) => Arc::new(
                FixedSizeBinaryArray::try_new(2, Buffer::from_vec(v), None)
                    .map_err(|e| Error::storage(e.to_string()))?,
            ),
            VectorValueBuf::I8(v) => Arc::new(Int8Array::from(v)),
            VectorValueBuf::I16(v) => Arc::new(Int16Array::from(v)),
            VectorValueBuf::I32(v) => Arc::new(Int32Array::from(v)),
            VectorValueBuf::I64(v) => Arc::new(Int64Array::from(v)),
        };
        Ok(Arc::new(FixedSizeListArray::new(
            self.spec.item_field()?,
            self.spec.dim as i32,
            child,
            self.nulls.finish(),
        )))
    }
}

/// Decoded batch reader for one promoted vector column: downcasts the
/// `FixedSizeListArray` and its primitive child once per batch.
pub(in crate::codec::parquet) struct VectorValues<'a> {
    spec: VectorColumn,
    list: &'a FixedSizeListArray,
    child: VectorChild<'a>,
}

enum VectorChild<'a> {
    F32(&'a Float32Array),
    F64(&'a Float64Array),
    F16(&'a Float16Array),
    Bf16(&'a FixedSizeBinaryArray),
    I8(&'a Int8Array),
    I16(&'a Int16Array),
    I32(&'a Int32Array),
    I64(&'a Int64Array),
}

impl<'a> VectorValues<'a> {
    pub(super) fn column(batch: &'a RecordBatch, index: usize, spec: VectorColumn) -> Result<Self> {
        let wrong = || {
            Error::storage(format!(
                "wide column {index} does not carry {spec:?} values"
            ))
        };
        let list = batch
            .column(index)
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .ok_or_else(wrong)?;
        if list.value_length() != spec.dim as i32 {
            return Err(wrong());
        }
        let values = list.values();
        let child = match spec.item_data_type().ok_or_else(wrong)? {
            DataType::Float32 => {
                VectorChild::F32(values.as_any().downcast_ref().ok_or_else(wrong)?)
            }
            DataType::Float64 => {
                VectorChild::F64(values.as_any().downcast_ref().ok_or_else(wrong)?)
            }
            DataType::Float16 => {
                VectorChild::F16(values.as_any().downcast_ref().ok_or_else(wrong)?)
            }
            DataType::FixedSizeBinary(2) => {
                let arr: &'a FixedSizeBinaryArray =
                    values.as_any().downcast_ref().ok_or_else(wrong)?;
                if arr.value_length() != 2 {
                    return Err(wrong());
                }
                VectorChild::Bf16(arr)
            }
            DataType::Int8 => VectorChild::I8(values.as_any().downcast_ref().ok_or_else(wrong)?),
            DataType::Int16 => VectorChild::I16(values.as_any().downcast_ref().ok_or_else(wrong)?),
            DataType::Int32 => VectorChild::I32(values.as_any().downcast_ref().ok_or_else(wrong)?),
            DataType::Int64 => VectorChild::I64(values.as_any().downcast_ref().ok_or_else(wrong)?),
            _ => return Err(wrong()),
        };
        Ok(Self { spec, list, child })
    }

    pub(super) fn carries(&self, i: usize) -> bool {
        !self.list.is_null(i)
    }

    pub(super) fn bytes(&self, _i: usize) -> u64 {
        // Arrow `FixedSizeList` allocates its child elements contiguously for
        // every row in the batch, null or carried, so the row envelope charges
        // the packed column width unconditionally to bound decoded allocations.
        self.spec.decoded_bytes()
    }

    /// Decode row `i`'s vector directly into its packed `VectorCoords` buffer
    /// and validate through [`Value::try_vector`] (rejecting crafted non-finite
    /// floats or out-of-range values without panicking).
    pub(super) fn value(&self, i: usize) -> Result<Option<Value>> {
        if self.list.is_null(i) {
            return Ok(None);
        }
        let dim = self.spec.dim as usize;
        let offset = self.list.value_offset_at(i);
        let end = offset + dim;
        // Arrow/Parquet may mark child placeholder slots under *null* outer
        // list rows as null even when `item` is non-nullable; refuse any null
        // coordinate inside a non-null vector row instead.
        if let Some(child_nulls) = self.list.values().nulls() {
            if child_nulls.slice(offset, dim).null_count() > 0 {
                return Err(Error::storage(
                    "wide vector column contains null coordinates",
                ));
            }
        }
        let coords = match self.child {
            VectorChild::F32(a) => {
                let slice: Arc<[f32]> = Arc::from(&a.values()[offset..end]);
                VectorCoords::from_f32(slice)
            }
            VectorChild::F64(a) => {
                let slice: Arc<[f64]> = Arc::from(&a.values()[offset..end]);
                VectorCoords::from_f64(slice)
            }
            VectorChild::F16(a) => {
                let bits: Arc<[u16]> = a.values()[offset..end]
                    .iter()
                    .map(|h| h.to_bits())
                    .collect();
                VectorCoords::from_f16_bits(bits)
            }
            VectorChild::Bf16(a) => {
                let byte_start = (a.offset() + offset) * 2;
                let raw = &a.value_data()[byte_start..byte_start + dim * 2];
                let (chunks, rest) = raw.as_chunks::<2>();
                debug_assert!(rest.is_empty());
                let bits: Arc<[u16]> = chunks.iter().map(|c| u16::from_le_bytes(*c)).collect();
                VectorCoords::from_bf16_bits(bits)
            }
            VectorChild::I8(a) => {
                let ints: Arc<[i64]> = a.values()[offset..end]
                    .iter()
                    .map(|&x| i64::from(x))
                    .collect();
                VectorCoords::from_int(ints)
            }
            VectorChild::I16(a) => {
                let ints: Arc<[i64]> = a.values()[offset..end]
                    .iter()
                    .map(|&x| i64::from(x))
                    .collect();
                VectorCoords::from_int(ints)
            }
            VectorChild::I32(a) => {
                let ints: Arc<[i64]> = a.values()[offset..end]
                    .iter()
                    .map(|&x| i64::from(x))
                    .collect();
                VectorCoords::from_int(ints)
            }
            VectorChild::I64(a) => {
                let slice: Arc<[i64]> = Arc::from(&a.values()[offset..end]);
                VectorCoords::from_int(slice)
            }
        };
        Value::try_vector(self.spec.coord, coords)
            .map(Some)
            .map_err(|msg| Error::storage(format!("wide vector column: {msg}")))
    }
}

#[cfg(test)]
#[path = "vector_tests.rs"]
mod tests;
