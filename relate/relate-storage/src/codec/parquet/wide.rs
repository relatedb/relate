//! Wide-column shard schema derivation (ADR-0534). A part's promoted
//! columns come from its newly encoded rows: a key present on at least
//! [`promotes`]'s share of them, with one consistent flat type, becomes a
//! column; every other key stays in the residual tagged-JSON column.
//! Columns carried by a previous part the unit copies rows from are added
//! by the copy path, not here — copied rows are re-read, never re-derived.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use arrow::array::{Array, BooleanArray, Float64Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use relate_core::{Error, PropertyMap, Result, Value};
use relate_engine_api::{FlatShape, KeyShape, PromotedStats};

use crate::snapshot::Kind;

mod batch;
mod vector;
pub(crate) use batch::{
    adapt_copied_batch, max_copied_batch_rows, node_wide_batch, rel_wide_batch,
};
pub(in crate::codec::parquet) use vector::tune_vector_writer_properties;
pub(super) use vector::{declared_vector_bytes, valid_dim};
pub(crate) use vector::{VectorColumn, MAX_PROMOTED_VECTOR_ROW_BYTES};

pub(crate) const MAX_VECTOR_DECODE_BATCH_BYTES: u64 =
    (super::DECODE_BATCH_ROWS as u64) * MAX_PROMOTED_VECTOR_ROW_BYTES;

use vector::VectorValues;

/// The value shapes a promoted column can carry (ADR-0534, extended with
/// fixed-size vector columns). Every other `Value` variant stays in the
/// residual column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColumnType {
    Bool,
    Int,
    Float,
    Str,
    Vector(VectorColumn),
}

impl ColumnType {
    /// The one `Value`-to-column mapping. `None` = no promoted column shape:
    /// either an unpromoted complex value (list, map, temporal, …), an empty
    /// or over-wide vector, or `Null`, which callers treat as absent rather
    /// than residual.
    fn of_value(value: &Value) -> Option<Self> {
        match value {
            Value::Bool(_) => Some(Self::Bool),
            Value::Int(_) => Some(Self::Int),
            Value::Float(_) => Some(Self::Float),
            Value::String(_) => Some(Self::Str),
            Value::Vector { coord, coords } => {
                VectorColumn::of_vector(*coord, coords).map(Self::Vector)
            }
            _ => None,
        }
    }

    /// Whether the Vortex row-group store answers this column as one of its
    /// own promoted columns (ADR-0734 point 8). A vector column has no
    /// store-side promoted kind, so it stays in the compact records: the
    /// loader's store projection and its promoted-drop set both consult this
    /// one predicate, keeping the two in step.
    pub(super) fn store_promotable(self) -> bool {
        !matches!(self, Self::Vector(_))
    }

    /// The column a graph's scalar statistics shape names (ADR-0802).
    fn from_shape(shape: FlatShape) -> Self {
        match shape {
            FlatShape::Bool => Self::Bool,
            FlatShape::Int => Self::Int,
            FlatShape::Float => Self::Float,
            FlatShape::Str => Self::Str,
        }
    }
}

/// Whether `present` out of `rows` meets the promotion share — at least
/// half (ADR-0534). The one spelling of the threshold.
fn promotes(present: u64, rows: u64) -> bool {
    rows > 0 && present * 2 >= rows
}

/// The promoted `(key, type)` columns of the rows `props_of` yields, in
/// key order (a deterministic schema). `props_of` returns each visible
/// row's properties by id; an id with no visible row is skipped and does
/// not count toward the denominator.
pub(super) fn derive_columns(
    ids: &[i64],
    mut props_of: impl FnMut(i64) -> Result<Option<Arc<PropertyMap>>>,
) -> Result<Vec<(String, ColumnType)>> {
    let mut stats: PromotedStats<ColumnType> = PromotedStats::default();
    for &id in ids {
        let Some(props) = props_of(id)? else {
            continue;
        };
        stats.observe_row(props.iter(), ColumnType::of_value);
    }
    Ok(columns_from_stats(stats, Some))
}

/// The promoted columns a graph's own (scalar) statistics choose (ADR-0802),
/// through the same reduction as the writer's walk.
pub(super) fn columns_from_graph_stats(stats: PromotedStats) -> Vec<(String, ColumnType)> {
    columns_from_stats(stats, |shape| Some(ColumnType::from_shape(shape)))
}

/// The promoted `(key, type)` columns the statistics choose, in key order:
/// the one reduction both the row walk ([`derive_columns`]) and a graph's
/// own statistics (ADR-0802) go through, so the two cannot disagree.
pub(super) fn columns_from_stats<S: Copy>(
    stats: PromotedStats<S>,
    column: impl Fn(S) -> Option<ColumnType>,
) -> Vec<(String, ColumnType)> {
    let rows = stats.rows;
    let mut promoted = PromotedColumns::new();
    for (key, stat) in stats.keys {
        // A key over the byte bound stays in the residual column: its name
        // would repeat through the file's metadata
        // ([`MAX_PROMOTED_KEY_BYTES`]).
        if let KeyShape::Flat(shape) = stat.shape {
            if promotes(stat.present, rows) && key.len() <= MAX_PROMOTED_KEY_BYTES {
                if let Some(ty) = column(shape) {
                    promoted.try_insert(key, ty);
                }
            }
        }
    }
    promoted.into_vec()
}

/// Prefix every promoted column name carries, so a property key can never
/// collide with a reserved column (`id`, `labels`, `type`, `start_id`,
/// `end_id`, `properties`) — a key named `id` or `properties` is
/// representable (ADR-0534).
pub(super) const COLUMN_PREFIX: &str = "p_";

/// The most promoted columns one part carries (ADR-0534). A part's leaf
/// columns are its kind's reserved leaves plus at most this many plus the
/// residual, which keeps the ADR-0086 page envelope a bounded, plannable
/// row count; keys beyond the cap stay residual.
pub(crate) const MAX_PROMOTED_COLUMNS: usize = 32;

/// The most bytes a promoted column's key carries (ADR-0534). A key's
/// bytes become the column's name and repeat in every row group's
/// metadata, so an unbounded key could push a one-row shard's footer
/// past the cap every candidate is preflighted against — and a one-row
/// file cannot be halved, so its checkpoint would fail forever. Keys
/// over the bound stay in the residual column, and a part claiming one
/// is refused on read.
pub(crate) const MAX_PROMOTED_KEY_BYTES: usize = 64 * 1024;

/// The decoded in-memory bytes of `ty` on each row (0 for non-vector columns).
fn vector_row_bytes(ty: ColumnType) -> u64 {
    match ty {
        ColumnType::Vector(v) => v.decoded_bytes(),
        _ => 0,
    }
}

/// Sum the decoded bytes per row across all promoted vector columns in `columns`.
pub(crate) fn sum_vector_row_bytes(columns: &[(String, ColumnType)]) -> u64 {
    columns
        .iter()
        .map(|(_, ty)| vector_row_bytes(*ty))
        .fold(0u64, |acc, b| acc.saturating_add(b))
}

/// Accumulator bounding newly promoted columns to [`MAX_PROMOTED_COLUMNS`] and
/// newly promoted vector bytes to [`MAX_PROMOTED_VECTOR_ROW_BYTES`] (ADR-0086, ADR-0534).
struct PromotedColumns {
    columns: BTreeMap<String, ColumnType>,
    vector_row_bytes: u64,
}

impl PromotedColumns {
    fn new() -> Self {
        Self {
            columns: BTreeMap::new(),
            vector_row_bytes: 0,
        }
    }

    fn from_carried(carried: &[(String, ColumnType)]) -> Self {
        assert!(
            carried.len() <= MAX_PROMOTED_COLUMNS,
            "a carried column set over the cap breaks the page envelope's row bound"
        );
        Self {
            columns: carried.iter().cloned().collect(),
            vector_row_bytes: sum_vector_row_bytes(carried),
        }
    }

    fn try_insert(&mut self, key: String, ty: ColumnType) {
        if self.columns.len() >= MAX_PROMOTED_COLUMNS || self.columns.contains_key(&key) {
            return;
        }
        if let ColumnType::Vector(v) = ty {
            let Some(next) = self
                .vector_row_bytes
                .checked_add(v.decoded_bytes())
                .filter(|&n| n <= MAX_PROMOTED_VECTOR_ROW_BYTES)
            else {
                return;
            };
            self.vector_row_bytes = next;
        }
        self.columns.insert(key, ty);
    }

    fn into_vec(self) -> Vec<(String, ColumnType)> {
        self.columns.into_iter().collect()
    }
}

/// One part's columns: the previous parts' carried columns — a copied row
/// keeps its values only through them — plus the keys the part's encoded
/// rows promote and the carried set does not already hold, at most
/// [`MAX_PROMOTED_COLUMNS`] together, in key order. A carried key meeting
/// new values of another type keeps its column: those values take the
/// residual column per row, the copied rows keep theirs.
pub(super) fn merge_columns(
    carried: &[(String, ColumnType)],
    derived: Vec<(String, ColumnType)>,
) -> Vec<(String, ColumnType)> {
    // Carried keys are mandatory: a copied row's values live only in
    // their columns. They are all kept — the caller never merges a
    // carried set over the column cap, the invariant MAX_PROMOTED_COLUMNS
    // exists to keep enforceable (ADR-0086) — and derived keys fill what is
    // left within the column and vector row budget, in key order.
    let mut promoted = PromotedColumns::from_carried(carried);
    for (key, ty) in derived {
        promoted.try_insert(key, ty);
    }
    promoted.into_vec()
}

impl ColumnType {
    /// The Arrow `Field` this column is written as (nullable, with vector
    /// metadata where `self` is [`Self::Vector`]).
    fn field(self, name: String) -> Field {
        match self {
            Self::Bool => Field::new(name, DataType::Boolean, true),
            Self::Int => Field::new(name, DataType::Int64, true),
            Self::Float => Field::new(name, DataType::Float64, true),
            Self::Str => Field::new(name, DataType::Utf8, true),
            Self::Vector(v) => v.field(name),
        }
    }

    /// The inverse of [`Self::field`]: the promoted column type a `field`
    /// carries, `None` for anything that is not a promoted column shape.
    fn of_field(field: &Field) -> Option<Self> {
        if let Some(vec_col) = VectorColumn::of_field(field) {
            return Some(Self::Vector(vec_col));
        }
        if !field.metadata().is_empty() {
            return None;
        }
        match field.data_type() {
            DataType::Boolean => Some(Self::Bool),
            DataType::Int64 => Some(Self::Int),
            DataType::Float64 => Some(Self::Float),
            DataType::Utf8 => Some(Self::Str),
            _ => None,
        }
    }
}

/// Helper extracting a promoted column's property key and type from an Arrow `Field`.
fn promoted_field(field: &Field) -> Option<(&str, ColumnType)> {
    let key = field.name().strip_prefix(COLUMN_PREFIX)?;
    if key.len() > MAX_PROMOTED_KEY_BYTES {
        return None;
    }
    let ty = ColumnType::of_field(field)?;
    Some((key, ty))
}

/// The wide schema of one part: the kind's fixed columns, the promoted
/// property columns in `columns` order, then the residual tagged-JSON
/// column. Always carries the residual column — near-empty is the common
/// case, and a uniform schema keeps the reader one path (ADR-0534).
pub(super) fn wide_schema(kind: Kind, columns: &[(String, ColumnType)]) -> Arc<Schema> {
    let mut fields = match kind {
        Kind::Node => vec![
            Field::new("id", DataType::Int64, false),
            Field::new(
                "labels",
                DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
                true,
            ),
        ],
        Kind::Rel => vec![
            Field::new("id", DataType::Int64, false),
            Field::new("start_id", DataType::Int64, false),
            Field::new("end_id", DataType::Int64, false),
            Field::new("type", DataType::Utf8, true),
        ],
    };
    for (key, ty) in columns {
        fields.push(ty.field(format!("{COLUMN_PREFIX}{key}")));
    }
    fields.push(Field::new("properties", DataType::Utf8, true));
    Arc::new(Schema::new(fields))
}

/// The kind's reserved head width: the fields of [`Kind::schema`] minus
/// its trailing residual — the one derivation every wide-shape reader
/// consults, never restated as a literal.
pub(super) fn reserved_width(kind: Kind) -> usize {
    kind.schema().fields().len() - 1
}

/// Recover the promoted columns from a part's schema — the inverse of
/// [`wide_schema`], and the one place the wide shape is read back. `None`
/// when `schema` is not a valid wide schema for `kind`: the head must be
/// the kind's reserved columns exactly, every middle column must be a
/// prefixed flat column with a unique key, and the last must be the
/// residual column.
pub(super) fn recover_columns(kind: Kind, schema: &Schema) -> Option<Vec<(String, ColumnType)>> {
    let fixed = kind.schema();
    let reserved = reserved_width(kind);
    let fields = schema.fields();
    if fields.len() < reserved + 1 {
        return None;
    }
    let (head, tail) = fields.split_at(reserved);
    // One `Field` equality — the contract the copy path and the shard
    // writer already run — so a part whose reserved columns differ in
    // name, Arrow type or nullability does not pass as the kind's schema.
    if !head
        .iter()
        .zip(fixed.fields())
        .all(|(field, canonical)| field == canonical)
    {
        return None;
    }
    let (middle, residual) = tail.split_at(tail.len() - 1);
    let residual_of = fixed.fields().last()?;
    if residual[0] != *residual_of {
        return None;
    }
    // The writer's bounds, held on read too (ADR-0086): a part declaring
    // columns over MAX_PROMOTED_COLUMNS or keys over MAX_PROMOTED_KEY_BYTES
    // is malformed (never a valid shard to admit), bounding decoded child
    // allocations ahead of Arrow's page and batch readers.
    if middle.len() > MAX_PROMOTED_COLUMNS {
        return None;
    }
    let mut columns: Vec<(String, ColumnType)> = Vec::with_capacity(middle.len());
    let mut seen = BTreeSet::new();
    for field in middle {
        let (key, ty) = promoted_field(field)?;
        if !seen.insert(key.to_string()) {
            return None;
        }
        columns.push((key.to_string(), ty));
    }
    Some(columns)
}

/// Decoded row bytes across all promoted vector columns in `target` absent from `source`.
pub(crate) fn missing_promoted_vector_row_bytes(source: &Schema, target: &Schema) -> u64 {
    target
        .fields()
        .iter()
        .filter(|field| source.index_of(field.name()).is_err())
        .filter_map(|field| promoted_field(field))
        .map(|(_, ty)| vector_row_bytes(ty))
        .fold(0u64, |acc, b| acc.saturating_add(b))
}

/// One promoted column's decoded values (ADR-0534): the read-side half of
/// the `ColumnType` mapping, downcast once per batch. A null slot is the
/// row's absence of the key — or its rerouted value, which the residual
/// column carries.
pub(super) enum ColumnValues<'a> {
    Bool(&'a BooleanArray),
    Int(&'a Int64Array),
    Float(&'a Float64Array),
    Str(&'a StringArray),
    Vector(VectorValues<'a>),
}

impl<'a> ColumnValues<'a> {
    /// The column at `index` of `batch`, which carries `ty`'s values.
    pub(super) fn column(batch: &'a RecordBatch, index: usize, ty: ColumnType) -> Result<Self> {
        let column: &'a dyn Array = batch.column(index).as_ref();
        let wrong = || Error::storage(format!("wide column {index} does not carry {ty:?} values"));
        Ok(match ty {
            ColumnType::Bool => Self::Bool(column.as_any().downcast_ref().ok_or_else(wrong)?),
            ColumnType::Int => Self::Int(column.as_any().downcast_ref().ok_or_else(wrong)?),
            ColumnType::Float => Self::Float(column.as_any().downcast_ref().ok_or_else(wrong)?),
            ColumnType::Str => Self::Str(column.as_any().downcast_ref().ok_or_else(wrong)?),
            ColumnType::Vector(v) => Self::Vector(VectorValues::column(batch, index, v)?),
        })
    }

    /// Row `i`'s value, or `None` for its null slot. Fallible because a
    /// promoted vector column validates every decoded coordinate against
    /// [`Value::try_vector`] (rejecting crafted non-finite floats).
    pub(super) fn value(&self, i: usize) -> Result<Option<Value>> {
        match self {
            Self::Bool(a) => Ok((!a.is_null(i)).then(|| Value::Bool(a.value(i)))),
            Self::Int(a) => Ok((!a.is_null(i)).then(|| Value::Int(a.value(i)))),
            Self::Float(a) => Ok((!a.is_null(i)).then(|| Value::Float(a.value(i)))),
            Self::Str(a) => Ok((!a.is_null(i)).then(|| Value::String(a.value(i).into()))),
            Self::Vector(v) => v.value(i),
        }
    }

    /// Whether row `i`'s slot carries a value — the key is retained only
    /// then, so only then does the row envelope count the key's bytes.
    pub(super) fn carries(&self, i: usize) -> bool {
        match self {
            Self::Bool(a) => !a.is_null(i),
            Self::Int(a) => !a.is_null(i),
            Self::Float(a) => !a.is_null(i),
            Self::Str(a) => !a.is_null(i),
            Self::Vector(v) => v.carries(i),
        }
    }

    /// Row `i`'s decoded value bytes, for the ADR-0086 row envelope: the
    /// flat shapes are fixed-width beside `Str`, which carries its text,
    /// and `Vector`, which carries its packed coordinate slice.
    pub(super) fn bytes(&self, i: usize) -> u64 {
        match self {
            Self::Str(a) if !a.is_null(i) => a.value(i).len() as u64,
            Self::Vector(v) => v.row_bytes(),
            Self::Str(_) | Self::Bool(_) | Self::Int(_) | Self::Float(_) => 8,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Property-map inserts [`overlay_values`] made since the last call: the
    /// seat of ADR-0734 point 8's skip — a row whose map took no promoted
    /// cell inserts none, where an insert-then-drop would count each one.
    static OVERLAY_INSERTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Property-map inserts [`overlay_values`] made since the last call.
#[cfg(test)]
#[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
pub(super) fn take_overlay_inserts() -> usize {
    OVERLAY_INSERTS.replace(0)
}

/// Overlay row `i`'s column values onto its decoded residual map — the
/// read-side counterpart of [`place_columns`]: a column speaks for its
/// key on the rows it carries, a null slot leaves the residual's entry,
/// which is where a rerouted or unpromoted value lives. A `dropped` key's
/// cell is the column source's, so it is never inserted; a null slot
/// still leaves the residual entry untouched either way.
pub(super) fn overlay_values(
    values: &[ColumnValues<'_>],
    properties: &mut BTreeMap<String, Value>,
    columns: &[(String, ColumnType)],
    i: usize,
    dropped: &[&str],
) -> Result<()> {
    debug_assert_eq!(columns.len(), values.len());
    for ((key, _), val) in columns.iter().zip(values) {
        if dropped.contains(&key.as_str()) {
            continue;
        }
        if let Some(value) = val.value(i)? {
            #[cfg(test)]
            OVERLAY_INSERTS.with(|count| count.set(count.get() + 1));
            properties.insert(key.clone(), value);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
