//! The row-group table (ADR-1065): one Vortex file per checkpoint part,
//! written with true `G`-row chunks (`with_row_block_size(G)` and no
//! byte-target coalescing, so the zone maps and the scan's split pruning work
//! at row-group granularity), an `id` column beside one nullable column per
//! promoted key, and per-group id ranges the engine keeps itself. This
//! module is the table alone — no graph, no memory charge, no dispatch;
//! the loader, the bounded decode cache and the reads build on it.

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

use relate_core::{Error, Result, Value};

use arrow::datatypes::{DataType as ArrowDataType, Schema as ArrowSchema};
use arrow::record_batch::RecordBatch;
use vortex::array::{ArrayRef, ExecutionCtx};
use vortex::arrow::ArrowSessionExt;
use vortex::buffer::ByteBuffer;
use vortex::expr::BoundExpression;
use vortex::file::{OpenOptionsSessionExt, VortexFile, WriteStrategyBuilder};
use vortex::io::session::RuntimeSessionExt;
use vortex::scalar::{PValue, Scalar, ScalarValue};
use vortex::session::VortexSession;
use vortex::VortexSessionDefault;

use super::columns::{chunks, projected_in};
use super::compat::{self, StoreBlocking, StoreRuntime};
use super::vortex_error;

/// The id column's name; a promoted key may not take it.
const ID_COLUMN: &str = "id";

/// The typed buffer a promoted key claims in one part (ADR-1065): the same
/// key may be Int here, Float-or-residual there, so the answer is per
/// (part, key) and never global.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PromotedKind {
    Bool,
    Int,
    Float,
    Utf8,
}

impl PromotedKind {
    /// The promoted kind an Arrow column carries — the loader's Arrow-batch
    /// column types (ADR-1065 point 2), `None` for any other Arrow type.
    fn of_arrow(data_type: &ArrowDataType) -> Option<Self> {
        match data_type {
            ArrowDataType::Boolean => Some(Self::Bool),
            ArrowDataType::Int64 => Some(Self::Int),
            ArrowDataType::Float64 => Some(Self::Float),
            ArrowDataType::Utf8 => Some(Self::Utf8),
            _ => None,
        }
    }
}

/// One row group's engine-side metadata: where it sits and which node ids
/// it spans. Zone statistics (min, max, null count) are Vortex's own and
/// live in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GroupMeta {
    pub(super) first_row: usize,
    pub(super) rows: usize,
    pub(super) id_min: i64,
    pub(super) id_max: i64,
}

impl GroupMeta {
    /// Whether the group's ids are exactly `id_min..=id_max` — no lane gap
    /// inside it. The ids are strictly ascending, so `id_max - id_min + 1`
    /// rows means every position in the span is present and an id's row is
    /// its offset from `id_min`, never an id-list binary search.
    pub(super) fn dense(&self) -> bool {
        self.id_max - self.id_min + 1 == self.rows as i64
    }
}

/// A sealed part: the Vortex file plus the runtime and session that read it.
pub(super) struct RowGroupTable {
    session: VortexSession,
    rt: StoreRuntime,
    vfile: VortexFile,
    groups: Vec<GroupMeta>,
    /// Each promoted column's name and its type in this part, in write
    /// order — the per-part `carries` answer, carried beside the file
    /// because a residual key has no column to ask the schema about. The
    /// label list is not a promoted key and lives in
    /// [`Self::label_column`].
    columns: Vec<(String, PromotedKind)>,
    /// The node part's label-list column name, when the part carries one —
    /// the store's whole-part answer for
    /// [`ColumnSource::labels`](super::column_source)' label reads. The
    /// column is recognized by its Arrow type (the one non-promoted
    /// `List<Utf8>`), never a name, and read back under the name it arrived
    /// with.
    label_column: Option<String>,
    /// The sealed file's own length: the retained compressed chunks the
    /// column source charges to the memory counter (ADR-1065 point 9).
    file_bytes: u64,
    /// Per promoted column, per row group, the serialized-array flat leaf that
    /// holds the group's rows and the group's offset inside it (ADR-1065's
    /// synchronous cold read): a cold point or whole-node read decodes the
    /// addressed row straight from the compressed block through this leaf,
    /// never a Vortex scan. `None` is a column whose chunk is not one
    /// serialized array (a dictionary's codes and values are separate leaves),
    /// which falls back to the span read.
    leaves: Vec<Vec<Option<cold_read::RowLeaf>>>,
    /// The projections this part reads with, bound and optimized once
    /// (ADR-1065's row-read item): a group read scans with the cached
    /// expression, so no per-call bind or optimize remains.
    bindings: Mutex<Bindings>,
}

/// One part's prepared projections: a per-column single-column projection,
/// built lazily.
#[derive(Default)]
struct Bindings {
    columns: HashMap<String, BoundExpression>,
}

/// The scalar probes retained per thread: the leaf chunk's identity (array
/// address, chunk index) beside the carried key, and the probe that keeps that
/// chunk's decode state. Bounded to [`RETAINED_PROBES`] entries, oldest
/// dropped first — a repeated read of a chunk decodes once, and the retained
/// memory never follows the read count.
const RETAINED_PROBES: usize = 8;

/// A retained probe's key: the leaf chunk's array address and chunk index
/// beside the carried key.
type ProbeKey = (usize, usize, u32);

/// One retained probe and the key it answers.
type RetainedProbe = (ProbeKey, vortex::array::RepeatedArrayProbe);

thread_local! {
    static PROBES: std::cell::RefCell<Vec<RetainedProbe>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
thread_local! {
    static PROBE_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The scalar probes built since the last take — the test counter proving a
/// repeated read reuses its retained probe.
#[cfg(test)]
pub(in crate::graph::vortex_store) fn take_probe_builds() -> u64 {
    PROBE_BUILDS.with(|builds| builds.replace(0))
}

/// The probes this thread currently retains — bounded by
/// [`RETAINED_PROBES`], independent of the number of reads.
#[cfg(test)]
pub(in crate::graph::vortex_store) fn retained_probes() -> usize {
    PROBES.with(|probes| probes.borrow().len())
}

/// The retained set's cap — the bound a test asserts against.
#[cfg(test)]
pub(in crate::graph::vortex_store) fn retained_probe_bound() -> usize {
    RETAINED_PROBES
}

/// Run `read` over the retained probe for `key`, building it from `chunk` on
/// first use; a full set drops its oldest entry first.
fn with_retained_probe<R>(
    key: ProbeKey,
    chunk: vortex::array::ArrayRef,
    read: impl FnOnce(&mut vortex::array::RepeatedArrayProbe) -> Result<R>,
) -> Result<R> {
    PROBES.with(|probes| {
        let mut probes = probes.borrow_mut();
        let index = match probes.iter().position(|(known, _)| *known == key) {
            Some(index) => index,
            None => {
                #[cfg(test)]
                PROBE_BUILDS.with(|builds| builds.set(builds.get() + 1));
                if probes.len() == RETAINED_PROBES {
                    probes.remove(0);
                }
                probes.push((key, chunk.repeated_probe()));
                probes.len() - 1
            }
        };
        read(&mut probes[index].1)
    })
}

impl RowGroupTable {
    /// Seal one part's decoded Arrow batches (ADR-1065 point 2) into a
    /// table: `schema` is the batch shape the parquet loader projects — the
    /// `id` column first, then one nullable column per promoted key, the
    /// bare key as the field name. The batches are pulled from `batches` one
    /// at a time as the loader decodes them, and each is converted with the
    /// Vortex Arrow bridge's `from_arrow_record_batch`; the promoted columns
    /// never pass through `Node` or `PropertyMap`. The part's ids are checked
    /// strictly ascending across the batches, and its groups are the id
    /// runs of `group_rows` rows, so a node id locates its part and group by
    /// the group id ranges.
    pub(super) fn from_arrow_batches(
        schema: &ArrowSchema,
        batches: impl Iterator<Item = Result<RecordBatch>>,
        group_rows: usize,
    ) -> Result<Self> {
        let fields = schema.fields();
        let id_field = fields
            .first()
            .ok_or_else(|| vortex_error("a column part needs an id column"))?;
        if id_field.name() != ID_COLUMN || id_field.data_type() != &ArrowDataType::Int64 {
            return Err(vortex_error(
                "a column part's first column is not the int64 id column",
            ));
        }
        let mut kinds = Vec::with_capacity(fields.len() - 1);
        let mut seen = BTreeSet::new();
        let mut label_column: Option<String> = None;
        for field in &fields[1..] {
            // The node part's label list is the one non-promoted column: a
            // `List<Utf8>`. It is sealed but never interned as a property
            // key, and read back under the name it arrived with.
            if matches!(
                field.data_type(),
                ArrowDataType::List(item)
                    if item.data_type() == &ArrowDataType::Utf8
            ) {
                if label_column.is_some() {
                    return Err(vortex_error(
                        "a column part carries more than one label-list column",
                    ));
                }
                label_column = Some(field.name().clone());
                continue;
            }
            let kind = PromotedKind::of_arrow(field.data_type()).ok_or_else(|| {
                vortex_error(format!(
                    "promoted column {:?} is not a promoted Arrow type",
                    field.name()
                ))
            })?;
            if field.name() == ID_COLUMN || !seen.insert(field.name().as_str()) {
                return Err(vortex_error(format!(
                    "column name {:?} is the id column or repeats",
                    field.name()
                )));
            }
            kinds.push((field.name().clone(), kind));
        }
        // The session's runtime outlives the conversion — a handle whose
        // runtime is dropped cannot be used (the spike's panic).
        let rt = StoreRuntime::new();
        let session = VortexSession::default().with_handle(rt.handle());
        let arrow = session.arrow();
        let mut arrays: Vec<ArrayRef> = Vec::new();
        let mut ids: Vec<i64> = Vec::new();
        for batch in batches {
            let batch = batch?;
            if batch.schema().as_ref() != schema {
                return Err(vortex_error(
                    "a column part's batches disagree on their schema",
                ));
            }
            let column = batch
                .column(0)
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .ok_or_else(|| vortex_error("a column part's id column is not int64"))?;
            ids.extend(column.values().iter().copied());
            arrays.push(
                arrow
                    .from_arrow_record_batch(batch, schema)
                    .map_err(vortex_error)?,
            );
        }
        seal(arrays, &ids, kinds, label_column, group_rows)
    }

    /// The sealed label-list column's name, when this part carries one.
    pub(super) fn label_column(&self) -> Option<&str> {
        self.label_column.as_deref()
    }

    pub(super) fn groups(&self) -> &[GroupMeta] {
        &self.groups
    }

    /// The sealed file's byte length — the retained compressed chunks.
    pub(super) fn file_bytes(&self) -> u64 {
        self.file_bytes
    }

    /// The names of this part's promoted columns, in write order — the keys
    /// of which this part carries a column.
    pub(super) fn column_names(&self) -> impl Iterator<Item = &str> {
        self.columns.iter().map(|(name, _)| name.as_str())
    }

    /// The type `key` is promoted as in this part, or `None` when the key is
    /// residual here (it may still be a typed column in another part).
    pub(super) fn column_kind(&self, key: &str) -> Option<PromotedKind> {
        self.columns
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, kind)| *kind)
    }

    /// One column of one row group, decoded whole — the batched reads' decode;
    /// a whole column is never read.
    pub(super) fn read_group(
        &self,
        column: &str,
        group: usize,
        ctx: &mut ExecutionCtx,
    ) -> Result<Vec<Option<Value>>> {
        let meta = self.group_meta(group)?;
        let start = meta.first_row as u64;
        self.decode_range(column, start..start + meta.rows as u64, meta.rows, ctx)
    }

    /// One column of one row group as its decoded array (the group's own rows,
    /// no per-value decode): the batched typed decode's scan fallback for a
    /// chunk the block reader does not answer. Over [`projected_in`] with the
    /// prepared projection, confined to the group's row range.
    pub(super) fn group_field(
        &self,
        column: &str,
        group: usize,
    ) -> Result<vortex::array::ArrayRef> {
        let meta = self.group_meta(group)?;
        let start = meta.first_row as u64;
        let projection = self.column_projection(column)?;
        projected_in(
            &self.rt,
            &self.vfile,
            &projection,
            column,
            Some(start..start + meta.rows as u64),
        )
    }

    /// The group's offset inside the chunk its block reader decoded, or `None`
    /// when the chunk is not one serialized array (the scan fallback answers).
    pub(in crate::graph::vortex_store) fn leaf_offset(
        &self,
        index: usize,
        group: usize,
    ) -> Option<usize> {
        self.leaves
            .get(index)
            .and_then(|groups| groups.get(group))
            .and_then(Option::as_ref)
            .map(|leaf| leaf.offset as usize)
    }

    /// The Vortex session the decoded arrays export through.
    pub(super) fn session(&self) -> &VortexSession {
        &self.session
    }

    /// `column`'s prepared single-column projection, bound and optimized on
    /// first use and cached for every later read (ADR-1065's row-read item).
    fn column_projection(&self, column: &str) -> Result<BoundExpression> {
        let mut bindings = self.bindings.lock().unwrap();
        if let Some(bound) = bindings.columns.get(column) {
            return Ok(bound.clone());
        }
        let bound = super::columns::bind_column(&self.vfile, column)?;
        bindings.columns.insert(column.to_owned(), bound.clone());
        Ok(bound)
    }

    /// One row group's metadata, or the typed out-of-range error.
    fn group_meta(&self, group: usize) -> Result<GroupMeta> {
        self.groups
            .get(group)
            .copied()
            .ok_or_else(|| vortex_error(format!("row group {group} is out of range")))
    }

    /// Decode `column` over `rows`, an absolute row range of the part, and
    /// check it yields the expected row count — the one decode over
    /// [`projected_in`], shared by the group and single-row reads. The
    /// column's projection is bound once and reused.
    fn decode_range(
        &self,
        column: &str,
        rows: std::ops::Range<u64>,
        expected: usize,
        ctx: &mut ExecutionCtx,
    ) -> Result<Vec<Option<Value>>> {
        let projection = self.column_projection(column)?;
        let field = projected_in(&self.rt, &self.vfile, &projection, column, Some(rows))?;
        let values = self.decode_field(&field, expected, ctx)?;
        if values.len() != expected {
            return Err(vortex_error(format!(
                "{column:?} decoded {} rows, expected {expected}",
                values.len()
            )));
        }
        Ok(values)
    }

    /// One projected column array's cells at `rows` (absolute rows inside
    /// `field`, ascending): the one decode loop the group, span and batch
    /// reads share, so a read materializes exactly the rows it names. The
    /// caller's one context executes every chunk of the read.
    pub(in crate::graph::vortex_store) fn cells_at(
        &self,
        field: &vortex::array::ArrayRef,
        rows: &[usize],
        ctx: &mut ExecutionCtx,
    ) -> Result<Vec<Option<Value>>> {
        let mut values = Vec::with_capacity(rows.len());
        let mut wanted = rows.iter().copied().peekable();
        let mut base = 0usize;
        for chunk in chunks(field) {
            let end = base + chunk.len();
            if wanted.peek().is_none() {
                break;
            }
            let mut probe = chunk.repeated_probe();
            while let Some(&row) = wanted.peek() {
                if row >= end {
                    break;
                }
                let scalar = probe
                    .execute_scalar(row - base, ctx)
                    .map_err(vortex_error)?;
                values.push(scalar_value(&scalar)?);
                wanted.next();
            }
            base = end;
        }
        Ok(values)
    }

    /// The named rows' cells from one leaf chunk array, through a scalar probe
    /// retained between calls: the probe keeps the encoding's decode state, so
    /// a repeated read of the same chunk decodes once and every later call
    /// only extracts its rows. The retained set is bounded per thread
    /// ([`RETAINED_PROBES`], oldest dropped first) and keyed by the chunk's
    /// identity, so it never serves a different chunk's cells and its memory
    /// is independent of the number of reads.
    pub(in crate::graph::vortex_store) fn probed_cells(
        &self,
        array: &vortex::array::ArrayRef,
        kid: u32,
        rows: &[usize],
        ctx: &mut ExecutionCtx,
    ) -> Result<Vec<Option<Value>>> {
        let array_key = array.addr();
        let mut values = Vec::with_capacity(rows.len());
        let mut next = rows.iter().copied().peekable();
        let mut base = 0usize;
        for (chunk_index, chunk) in chunks(array).into_iter().enumerate() {
            let end = base + chunk.len();
            if next.peek().is_none() {
                break;
            }
            with_retained_probe((array_key, chunk_index, kid), chunk, |probe| {
                while let Some(&row) = next.peek() {
                    if row >= end {
                        break;
                    }
                    let scalar = probe
                        .execute_scalar(row - base, ctx)
                        .map_err(vortex_error)?;
                    values.push(scalar_value(&scalar)?);
                    next.next();
                }
                Ok(())
            })?;
            base = end;
        }
        Ok(values)
    }

    /// The whole array's cells, in row order.
    fn decode_field(
        &self,
        field: &vortex::array::ArrayRef,
        expected: usize,
        ctx: &mut ExecutionCtx,
    ) -> Result<Vec<Option<Value>>> {
        let rows: Vec<usize> = (0..expected).collect();
        self.cells_at(field, &rows, ctx)
    }

    /// The per-group zone (min, max, null count) for `column`, read from the
    /// file's own statistics: only the small zone table is decoded, never
    /// column data (ADR-1065 point 1; verified against the writer for every
    /// promoted type in the node-10 spike).
    pub(super) fn group_stats(
        &self,
        column: &str,
        ctx: &mut ExecutionCtx,
    ) -> Result<Vec<GroupZone>> {
        if self.groups.is_empty() {
            return Ok(Vec::new());
        }
        zones::group_stats(&self.rt, &self.vfile, column, ctx)
    }

    /// One group's ascending node ids, decoded once — the batched read locates
    /// each requested id's row inside its group by a binary search of this
    /// list (ADR-1065 point 3), so it reads it once per touched group rather
    /// than once per id. A point read over a gapped group falls back to the
    /// same list; a dense group never decodes it.
    pub(super) fn group_ids(&self, group: usize, ctx: &mut ExecutionCtx) -> Result<Vec<i64>> {
        self.read_group(ID_COLUMN, group, ctx)?
            .into_iter()
            .map(|cell| match cell {
                Some(Value::Int(id)) => Ok(id),
                None => Err(vortex_error(format!("row group {group} has a null id"))),
                Some(other) => Err(vortex_error(format!(
                    "row group {group} has a non-integer id {other:?}"
                ))),
            })
            .collect()
    }
}

/// Seal `arrays` — the part's rows in `ids` order, split across the decoded
/// batches — into one table of `group_rows`-row groups with `columns`' kinds:
/// the loader's one write path, producing the chunked file the per-group
/// reads expect.
fn seal(
    arrays: Vec<ArrayRef>,
    ids: &[i64],
    columns: Vec<(String, PromotedKind)>,
    label_column: Option<String>,
    group_rows: usize,
) -> Result<RowGroupTable> {
    if group_rows == 0 {
        return Err(vortex_error("a row group needs at least one row"));
    }
    if ids.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(vortex_error("part ids are not strictly ascending"));
    }
    let rows: usize = arrays.iter().map(|array| array.len()).sum();
    if arrays.is_empty() || rows != ids.len() {
        return Err(vortex_error(format!(
            "a part's batches hold {rows} rows for {} ids",
            ids.len()
        )));
    }
    let dtype = arrays[0].dtype().clone();
    let groups: Vec<GroupMeta> = ids
        .chunks(group_rows)
        .enumerate()
        .map(|(g, chunk)| GroupMeta {
            first_row: g * group_rows,
            rows: chunk.len(),
            id_min: chunk[0],
            id_max: chunk[chunk.len() - 1],
        })
        .collect();
    let rt = StoreRuntime::new();
    let session = VortexSession::default().with_handle(rt.handle());
    let strategy = WriteStrategyBuilder::from_session(&session)
        .with_row_block_size(group_rows)
        .with_data_block_target_bytes(None)
        .build();
    let bytes = compat::write_file(&rt, &session, strategy, dtype, arrays)?;
    let file_bytes = bytes.len() as u64;
    let vfile = session
        .open_options()
        .open_buffer(ByteBuffer::copy_from(&bytes))
        .map_err(vortex_error)?;
    let leaves = cold_read::chunk_leaves(&vfile, &columns, &groups)?;
    Ok(RowGroupTable {
        session,
        rt,
        vfile,
        groups,
        columns,
        label_column,
        file_bytes,
        leaves,
        bindings: Mutex::new(Bindings::default()),
    })
}

/// A decoded scalar as an engine value: `None` is the absent cell, and the
/// label list decodes as a `Value::List` of strings. The writer narrows an
/// integer or float column into its compressed physical width (a bit-packed
/// `U16`, a FastLanes integer, a `F32`), so every primitive width is widened
/// to the engine's `Int`/`Float` — the same lossless widening the typed
/// column decode applies (`read_ints`/`read_floats` in `column.rs`).
fn scalar_value(scalar: &Scalar) -> Result<Option<Value>> {
    match scalar.value() {
        None => Ok(None),
        Some(ScalarValue::Bool(flag)) => Ok(Some(Value::Bool(*flag))),
        Some(ScalarValue::Primitive(PValue::I64(v))) => Ok(Some(Value::Int(*v))),
        Some(ScalarValue::Primitive(PValue::I32(v))) => Ok(Some(Value::Int(*v as i64))),
        Some(ScalarValue::Primitive(PValue::I16(v))) => Ok(Some(Value::Int(*v as i64))),
        Some(ScalarValue::Primitive(PValue::I8(v))) => Ok(Some(Value::Int(*v as i64))),
        Some(ScalarValue::Primitive(PValue::U64(v))) => Ok(Some(Value::Int(*v as i64))),
        Some(ScalarValue::Primitive(PValue::U32(v))) => Ok(Some(Value::Int(*v as i64))),
        Some(ScalarValue::Primitive(PValue::U16(v))) => Ok(Some(Value::Int(*v as i64))),
        Some(ScalarValue::Primitive(PValue::U8(v))) => Ok(Some(Value::Int(*v as i64))),
        Some(ScalarValue::Primitive(PValue::F64(v))) => Ok(Some(Value::Float(*v))),
        Some(ScalarValue::Primitive(PValue::F32(v))) => Ok(Some(Value::Float(f64::from(*v)))),
        Some(ScalarValue::Utf8(text)) => {
            Ok(Some(Value::String(std::sync::Arc::from(text.as_str()))))
        }
        Some(ScalarValue::Tuple(items)) => {
            let mut labels = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Some(ScalarValue::Utf8(text)) => {
                        labels.push(Value::String(std::sync::Arc::from(text.as_str())));
                    }
                    other => {
                        return Err(Error::storage(format!(
                            "a decoded label list holds {other:?} — a broken column"
                        )))
                    }
                }
            }
            Ok(Some(Value::List(labels.into())))
        }
        Some(other) => Err(Error::storage(format!(
            "a decoded {other:?} is outside the promoted column set — a broken column"
        ))),
    }
}

/// One row group's zone: the min/max the writer recorded over the group's
/// non-null values (`None` for an all-null group or a kind with no bound),
/// and the group's null count. Whether a bound is the value itself or the
/// writer's `bounded_min`/`bounded_max` truncation is decided by the zone
/// constructor ([`crate::exec::chunk::ColumnZone::from_stats`]) from the
/// bound's kind and length.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct GroupZone {
    pub(super) min: Option<Value>,
    pub(super) max: Option<Value>,
    pub(super) null_count: u64,
}

mod cold_read;
mod zones;
