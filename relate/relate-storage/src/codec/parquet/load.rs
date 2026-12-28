//! The Parquet read side (ADR-0022): one shard file decoded into the
//! graph — what wrote it ([`Origin`]), the file's decoded-envelope
//! accounting ([`Decoded`]), the per-kind row decoders the load workers
//! run on each batch, and the staging that installs their rows in bounded
//! slices.

use relate_core::atomic64::AtomicU64;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::Ordering;

use arrow::array::{Array, Int64Array, ListArray, StringArray};
use arrow::record_batch::RecordBatch;
use bytes::Bytes;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use relate_core::{Error, Node, Relationship, Result, Value};
use relate_engine_api::props_from_json;

use super::rules::ShardRules;
use super::{
    accumulate, check_row, encode, envelope, invalid, preflight, span, wide, ColumnType, Envelope,
    MAX_ROWS,
};
use crate::codec::model::{install_slice_bytes, Staged};
use crate::snapshot::Kind;
use span::SpanReaders;

/// Charge `add` to one of the file's shared counters, refusing when the
/// running total crosses `limit`. Every charge counts exactly once whichever
/// worker makes it, so the totals are the file's rather than a worker's.
fn charge(counter: &AtomicU64, add: u64, limit: u64, what: &str) -> Result<()> {
    let total = counter.fetch_add(add, Ordering::Relaxed).checked_add(add);
    match total {
        Some(total) if total <= limit => Ok(()),
        _ => Err(invalid(what)),
    }
}

/// Actual rows and decoded row bytes of one loaded file, held to the
/// ADR-0086 row and decoded envelopes across all of its batches. One
/// `Decoded` per file is shared by every span worker: the counters are
/// atomic adds and the limits are read once where the load starts, so the
/// file's envelopes hold while its spans decode concurrently — the row
/// that crosses an envelope refuses before it installs, not after the
/// workers join. Slices of its batch staged ahead of it may already be
/// installed ([`Staged`]); a failed open discards the graph.
pub(super) struct Decoded {
    limits: Envelope,
    /// The install slice, read with the limits on the loading thread so
    /// every worker of the file stages to the same bound.
    slice_bytes: u64,
    rows: AtomicU64,
    bytes: AtomicU64,
}

impl Decoded {
    pub(super) fn new() -> Self {
        Self {
            limits: envelope(),
            slice_bytes: install_slice_bytes(),
            rows: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        }
    }

    pub(super) fn batch(&self, rows: usize) -> Result<()> {
        charge(&self.rows, rows as u64, MAX_ROWS, "actual decoded rows")
    }

    pub(super) fn row(&self, bytes: u64) -> Result<()> {
        check_row(bytes, self.limits)?;
        charge(
            &self.bytes,
            bytes,
            self.limits.decoded,
            "actual decoded bytes",
        )
    }

    /// Read-side row-envelope accounting (ADR-0086): the row's decoded bytes
    /// toward its bound — the one byte of slack so the check that follows
    /// (`row` over `check_row`) refuses a row at exactly the bound instead of
    /// passing it. Every per-row decoder site charges through here, never its
    /// own copy of the bound.
    pub(super) fn count_row_bytes(&self, sum: &mut u64, add: u64, what: &str) -> Result<()> {
        accumulate(sum, add, self.limits.row.saturating_add(1), what)
    }
}

/// Loads one shard file into the graph ([`load_nodes`] or [`load_rels`]):
/// the file's bytes, and what wrote it, which decides the rules it is held
/// to.
pub(crate) type Loader = fn(&dyn relate_engine_api::GraphImport, Vec<u8>, Origin) -> Result<()>;

/// What wrote a loaded file, which decides the rules it is held to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// A manifest part declaring id range `[id_lo, id_hi)`, held to
    /// [`ShardRules`] over that range as a checkpoint copying from it holds
    /// it (ADR-0183).
    Part(Range<i64>),
    /// A format ≤ 2 monolith (ADR-0005), not held to [`ShardRules`]: its
    /// writer predates v0.4.0, the oldest known to write the shard schema
    /// and ids ascending and unique within a file, so its schema and row
    /// order are unknown. It declares no range, and keeps the loader's
    /// column-type, persisted-id and properties-object checks. No checkpoint
    /// copies from it.
    Monolith,
}

/// One decoded batch's rows, installed into the graph: the per-kind row
/// decoder a load worker runs on the batch it just decoded.
pub(super) type RowLoader = fn(
    &dyn relate_engine_api::GraphImport,
    &LoadAdmission,
    &RecordBatch,
    &Int64Array,
    &Decoded,
) -> Result<()>;

/// The validated admission and decode plan for one loaded file: either a
/// manifest part held to [`ShardRules`] decoding across concurrent worker
/// spans, or a legacy monolith decoding on one thread.
pub(super) enum LoadAdmission {
    Part(ShardRules),
    Monolith { batch_rows: usize },
}

impl LoadAdmission {
    /// The one policy for a slot a pre-shard monolith's writer could
    /// leave null and a manifest part's writer never does: a part —
    /// held to the shard rules, its writer one this binary knows —
    /// fails closed naming `what`; the monolith keeps its historical
    /// tolerance.
    pub(super) fn tolerated(&self, what: &str) -> Result<()> {
        match self {
            Self::Part(_) => Err(Error::storage(what)),
            Self::Monolith { .. } => Ok(()),
        }
    }

    /// The promoted columns for this file's admission (empty for a monolith).
    pub(super) fn columns(&self) -> &[(String, ColumnType)] {
        match self {
            Self::Part(rules) => rules.columns(),
            Self::Monolith { .. } => &[],
        }
    }

    /// Derive the decode plan for this admission across `workers` spans
    /// (manifest parts use `workers`, legacy monoliths decode on 1 thread).
    pub(super) fn span_plan(&self, workers: usize) -> super::span::SpanPlan {
        match self {
            Self::Part(rules) => super::span::SpanPlan {
                spans: workers,
                batch_rows: rules.decode_batch_rows(),
            },
            Self::Monolith { batch_rows } => super::span::SpanPlan {
                spans: 1,
                batch_rows: *batch_rows,
            },
        }
    }

    /// How node/rel ids in this file are validated: a part's ids are checked
    /// against its declared range via [`ShardRules::restart`]; a legacy monolith's
    /// ids are not constrained by a shard range.
    pub(super) fn id_source(&self) -> super::span::IdSource {
        match self {
            Self::Part(rules) => super::span::IdSource::Windowed(rules.restart()),
            Self::Monolith { .. } => super::span::IdSource::Unchecked,
        }
    }

    pub(super) fn open(
        origin: &Origin,
        builder: &ParquetRecordBatchReaderBuilder<Bytes>,
        kind: Kind,
    ) -> Result<Self> {
        match origin {
            Origin::Part(range) => {
                let rules = ShardRules::open(builder, kind, range.clone())?;
                Ok(Self::Part(rules))
            }
            Origin::Monolith => {
                // A monolith's ids are not held to the ascending-and-unique rule (only
                // parts are), so its rows install on one thread: a duplicate id keeps
                // file order instead of racing the spans.
                let batch_rows = super::monolith::admit_batch(builder)?;
                Ok(Self::Monolith { batch_rows })
            }
        }
    }
}

/// Read one loaded file's batches into `load` with its id column and, for
/// a manifest part, its promoted columns — read once per file from the
/// schema the part carries (ADR-0534): preflighted, counted against the
/// ADR-0086 row envelope, and held to schema bounds (manifest parts held
/// to [`ShardRules`], legacy monoliths held to vector row allocation bounds
/// via [`super::monolith::admit_batch`]). A monolith hands no columns — the
/// fixed layout, which is the wide schema with none — so one decode
/// path serves both shapes; it alone tolerates the pre-shard writers'
/// null label and type slots.
///
/// The file decodes through one reader per [`SpanReaders`] span, at most one
/// span per load thread of the current load scope ([`span::load`]): the
/// shared load pool decodes each span's batches and installs them as it
/// goes, charging the file's one [`Decoded`] and leasing one batch at a
/// time. Outside a load scope, or for a file too small to shard, the one
/// reader runs on the current thread.
fn load_batches(
    graph: &dyn relate_engine_api::GraphImport,
    bytes: Vec<u8>,
    kind: Kind,
    origin: &Origin,
    load: RowLoader,
) -> Result<()> {
    let file = Bytes::from(bytes);
    let builder = preflight(file.clone())?;
    let admission = LoadAdmission::open(origin, &builder, kind)?;
    let workers = relate_core::current_load_threads().get();
    let spans = SpanReaders::open(file, builder.metadata(), admission.span_plan(workers))?;
    span::load(spans, &admission, graph, load)
}

/// A shard's properties column: one tagged-JSON object per row.
struct Properties<'a>(&'a StringArray);

impl<'a> Properties<'a> {
    fn column(batch: &'a RecordBatch, index: usize) -> Result<Self> {
        let props = batch
            .column(index)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| Error::storage("properties column"))?;
        Ok(Self(props))
    }

    /// Row `i`'s JSON text, or `None` when the row has no properties.
    fn text(&self, i: usize) -> Option<&'a str> {
        (!self.0.is_null(i)).then(|| self.0.value(i))
    }

    /// Row `i`'s properties, decoded as the WAL decodes a property map: JSON
    /// other than an object is an error.
    fn decode(&self, i: usize) -> Result<BTreeMap<String, Value>> {
        let Some(text) = self.text(i) else {
            return Ok(BTreeMap::new());
        };
        let json: serde_json::Value =
            serde_json::from_str(text).map_err(|e| Error::storage(e.to_string()))?;
        props_from_json(&json)
    }
}

pub(crate) fn load_nodes(
    graph: &dyn relate_engine_api::GraphImport,
    bytes: Vec<u8>,
    origin: Origin,
) -> Result<()> {
    load_batches(graph, bytes, Kind::Node, &origin, wide_node_rows_compact)
}

/// The store-off node loader: every promoted key stays in the compact record.
fn wide_node_rows_compact(
    graph: &dyn relate_engine_api::GraphImport,
    admission: &LoadAdmission,
    batch: &RecordBatch,
    ids: &Int64Array,
    decoded: &Decoded,
) -> Result<()> {
    wide_node_rows(graph, admission, batch, ids, decoded, None)
}

fn row_labels(
    admission: &LoadAdmission,
    labels: &ListArray,
    i: usize,
    decoded: &Decoded,
    row_bytes: &mut u64,
) -> Result<Vec<String>> {
    let mut row_labels = Vec::new();
    if !labels.is_null(i) {
        let arr = labels.value(i);
        let items = arr
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| Error::storage("label items"))?;
        let phrases = Kind::Node.phrases();
        for j in 0..items.len() {
            if !items.is_null(j) {
                let label = items.value(j);
                decoded.count_row_bytes(row_bytes, label.len() as u64, phrases.row_bytes)?;
                row_labels.push(label.to_string());
            } else {
                admission.tolerated("node shard: null label")?;
            }
        }
    } else {
        admission.tolerated("node shard: null labels")?;
    }
    Ok(row_labels)
}

/// One node batch (ADR-0534): the reserved head, one typed column per
/// promoted key, and the residual tagged-JSON tail — a monolith the same
/// walk with no columns. The kind's labels feed the shared row tail;
/// a manifest part refuses a null label list or item, only a pre-shard
/// monolith's writer is tolerated (fail-closed for everything else).
pub(super) fn wide_node_rows(
    graph: &dyn relate_engine_api::GraphImport,
    admission: &LoadAdmission,
    batch: &RecordBatch,
    ids: &Int64Array,
    decoded: &Decoded,
    store_promoted: Option<&[(String, ColumnType)]>,
) -> Result<()> {
    let columns = admission.columns();
    let head = wide::reserved_width(Kind::Node);
    if batch.num_columns() != head + columns.len() + 1 {
        return Err(Error::storage("node shard: wide column layout"));
    }
    let labels = batch
        .column(1)
        .as_any()
        .downcast_ref::<ListArray>()
        .ok_or_else(|| Error::storage("labels column"))?;
    let values: Vec<wide::ColumnValues<'_>> = columns
        .iter()
        .enumerate()
        .map(|(j, (_, ty))| wide::ColumnValues::column(batch, head + j, *ty))
        .collect::<Result<_>>()?;
    let props = Properties::column(batch, head + columns.len())?;
    // The store-on path strips the keys the columnar store carries from the
    // compact record: the store is their one copy (ADR-1065). The count still
    // takes the full row, so it is resolved here by name.
    #[cfg(feature = "vortex-store")]
    let promoted_names: Option<Vec<String>> = store_promoted.map(|columns| {
        columns
            .iter()
            .filter(|(key, ty)| store_promoted_column(key, *ty))
            .map(|(key, _)| key.clone())
            .collect()
    });
    #[cfg(not(feature = "vortex-store"))]
    let promoted_names: Option<Vec<String>> = {
        let _ = store_promoted;
        None
    };
    let mut nodes = Staged::new(
        decoded.slice_bytes,
        |nodes: &[Node]| match &promoted_names {
            #[cfg(feature = "vortex-store")]
            Some(names) => graph.load_checkpoint_nodes_residual(nodes, names),
            _ => graph.load_checkpoint_nodes(nodes),
        },
    );
    for i in 0..batch.num_rows() {
        let mut row_bytes = encode::fixed_column_bytes(Kind::Node);
        let row_labels = row_labels(admission, labels, i, decoded, &mut row_bytes)?;
        let row = RowColumns {
            i,
            columns,
            values: &values,
            props: &props,
        };
        let (properties, row_bytes) = row.properties(Kind::Node, decoded, row_bytes)?;
        let node = Node::new(
            ids.value(i),
            std::sync::Arc::new(row_labels),
            relate_core::PropertyMap::share(properties),
        );
        nodes.push(node, row_bytes)?;
    }
    nodes.flush()
}

pub(crate) fn load_rels(
    graph: &dyn relate_engine_api::GraphImport,
    bytes: Vec<u8>,
    origin: Origin,
) -> Result<()> {
    load_batches(graph, bytes, Kind::Rel, &origin, wide_rel_rows)
}

/// One relationship batch (ADR-0534), the sibling of [`wide_node_rows`]:
/// the reserved head — ids, endpoints, the type — one typed column per
/// promoted key, the residual tail. A manifest part refuses a null type
/// slot, only a pre-shard monolith's writer is tolerated.
fn wide_rel_rows(
    graph: &dyn relate_engine_api::GraphImport,
    admission: &LoadAdmission,
    batch: &RecordBatch,
    ids: &Int64Array,
    decoded: &Decoded,
) -> Result<()> {
    let columns = admission.columns();
    let head = wide::reserved_width(Kind::Rel);
    if batch.num_columns() != head + columns.len() + 1 {
        return Err(Error::storage("relationship shard: wide column layout"));
    }
    let starts = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or_else(|| Error::storage("start_id column"))?;
    let ends = batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or_else(|| Error::storage("end_id column"))?;
    let types = batch
        .column(3)
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| Error::storage("type column"))?;
    let values: Vec<wide::ColumnValues<'_>> = columns
        .iter()
        .enumerate()
        .map(|(j, (_, ty))| wide::ColumnValues::column(batch, head + j, *ty))
        .collect::<Result<_>>()?;
    let props = Properties::column(batch, head + columns.len())?;
    let phrases = Kind::Rel.phrases();
    let mut rels = Staged::new(decoded.slice_bytes, |rels: &[Relationship]| {
        graph.load_checkpoint_rels(rels)
    });
    for i in 0..batch.num_rows() {
        let mut row_bytes = encode::fixed_column_bytes(Kind::Rel);
        let rel_type = if types.is_null(i) {
            admission.tolerated("relationship shard: null type")?;
            String::new()
        } else {
            let rel_type = types.value(i);
            decoded.count_row_bytes(&mut row_bytes, rel_type.len() as u64, phrases.row_bytes)?;
            rel_type.to_string()
        };
        let row = RowColumns {
            i,
            columns,
            values: &values,
            props: &props,
        };
        // The bulk installer checks the id and both endpoints, so the
        // decode does not re-validate them.
        let (properties, row_bytes) = row.properties(Kind::Rel, decoded, row_bytes)?;
        let rel = Relationship::new(
            ids.value(i),
            starts.value(i),
            ends.value(i),
            rel_type,
            relate_core::PropertyMap::share(properties),
        );
        rels.push(rel, row_bytes)?;
    }
    rels.flush()
}

/// One row's column side: everything the shared row tail reads — the
/// row's index in its batch, the promoted columns with their decoded
/// values, and the residual text column.
struct RowColumns<'a> {
    i: usize,
    columns: &'a [(String, ColumnType)],
    values: &'a [wide::ColumnValues<'a>],
    props: &'a Properties<'a>,
}

impl RowColumns<'_> {
    /// The per-row tail both decoders share (the read-side counterpart of
    /// the batch builders' shared loop): the row-envelope accounting over
    /// the columns' values — the retained key beside its value, the same
    /// bytes the legacy column counted inside its text — and the residual
    /// text, the decoded-row check, and the residual decode with the
    /// column overlay, returning the row's properties and its decoded
    /// bytes. The row id is checked by the bulk installer, not here.
    fn properties(
        &self,
        kind: Kind,
        decoded: &Decoded,
        mut row_bytes: u64,
    ) -> Result<(BTreeMap<String, Value>, u64)> {
        let phrases = kind.phrases();
        for ((key, _), value) in self.columns.iter().zip(self.values) {
            // A null slot retains neither the key nor its value; a carried
            // one retains both, and the envelope counts both.
            if value.carries(self.i) {
                decoded.count_row_bytes(&mut row_bytes, key.len() as u64, phrases.row_bytes)?;
            }
            decoded.count_row_bytes(&mut row_bytes, value.bytes(self.i), phrases.row_bytes)?;
        }
        if let Some(text) = self.props.text(self.i) {
            decoded.count_row_bytes(&mut row_bytes, text.len() as u64, phrases.row_bytes)?;
        }
        decoded.row(row_bytes)?;
        let mut properties = self.props.decode(self.i)?;
        wide::overlay_values(self.values, &mut properties, self.columns, self.i)?;
        Ok((properties, row_bytes))
    }
}

/// The store-on node load (ADR-1065 point 2): decode one parquet-wide node
/// part, install its rows through the ordinary wide decoder (the compact
/// records stay complete at this stage), and hand the part's promoted
/// columns — the `id` column plus one column per promoted key — to the
/// engine's column-batch hook as Arrow batches.
///
/// The part decodes on the load pool: its parquet row groups are cut one
/// span each and `workers` consecutive spans decode concurrently per wave
/// ([`NodePartBatches`]), the same [`current_load_threads`] parallelism the
/// ordinary node load runs. A wave's batches reach the hook in file order,
/// so the engine seals the same row-group table at every worker count, and
/// the loader retains one wave — never the part. Every rule the concurrent
/// path keeps still holds: the shard schema, the ids ascending across
/// batches and spans and inside the part range, and the ADR-0086 row and
/// decoded envelopes, charged by one [`Decoded`].
///
/// [`current_load_threads`]: relate_core::current_load_threads
#[cfg(feature = "vortex-store")]
pub(crate) mod column_import {
    use super::*;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReader;
    use std::collections::VecDeque;

    use super::super::rules::ascending;

    pub(crate) fn load_node_part(
        graph: &dyn relate_engine_api::GraphImport,
        bytes: Vec<u8>,
        origin: Origin,
    ) -> Result<()> {
        let file = Bytes::from(bytes);
        let builder = preflight(file.clone())?;
        let admission = LoadAdmission::open(&origin, &builder, Kind::Node)?;
        // Only a parquet-wide part carries promoted columns to import; a
        // pre-shard monolith has none, and the caller never routes one here.
        if matches!(admission, LoadAdmission::Monolith { .. }) {
            return Err(Error::storage(
                "column import takes parquet-wide parts, not a monolith",
            ));
        }
        let decoded = Decoded::new();
        // One span per parquet row group: a wave of `workers` consecutive groups
        // decodes on the pool, so the retained batches stay bounded by the wave
        // whatever the part's size.
        let spans = SpanReaders::open(
            file,
            builder.metadata(),
            admission.span_plan(builder.metadata().num_row_groups()),
        )?;
        let mut batches = NodePartBatches {
            spans,
            workers: relate_core::current_load_threads().get(),
            next_span: 0,
            last_id: None,
            ready: VecDeque::new(),
            in_flight: None,
            admission: &admission,
            graph,
            decoded: &decoded,
        }
        .peekable();
        // A part with no rows hands the hook nothing; one with rows streams its
        // batches in file order as the pool decodes them.
        if batches.peek().is_none() {
            return Ok(());
        }
        graph.import_node_part(&mut batches)
    }

    /// One parquet-wide node part's promoted-column batches, pulled by the
    /// engine's hook: every pull that finds the buffer empty decodes the next
    /// wave — up to `workers` consecutive parquet row groups on the load pool —
    /// installing each decoded batch's rows in the compact records and
    /// buffering its projection to the hook's shape. The wave's results come
    /// back in span order, so the hook always receives the part's batches in
    /// file order. A batch's transient lease is held until the next pull, so
    /// the bytes the hook retains are charged and the loader itself holds one
    /// wave, never the part.
    struct NodePartBatches<'a> {
        spans: SpanReaders,
        workers: usize,
        next_span: usize,
        /// The last id of the spans decoded so far, checked across the wave
        /// boundary as [`span::load`] checks across its spans.
        last_id: Option<i64>,
        ready: VecDeque<(RecordBatch, relate_core::TransientLease)>,
        in_flight: Option<relate_core::TransientLease>,
        admission: &'a LoadAdmission,
        graph: &'a dyn relate_engine_api::GraphImport,
        decoded: &'a Decoded,
    }

    impl Iterator for NodePartBatches<'_> {
        type Item = Result<RecordBatch>;

        fn next(&mut self) -> Option<Self::Item> {
            // The hook has converted and dropped the previous batch by the time
            // it pulls the next one, so that batch's lease ends here.
            self.in_flight = None;
            while self.ready.is_empty() {
                if self.next_span >= self.spans.span_count() {
                    return None;
                }
                if let Err(error) = self.fill_wave() {
                    return Some(Err(error));
                }
            }
            let (batch, lease) = self.ready.pop_front().expect("ready is non-empty");
            self.in_flight = Some(lease);
            Some(Ok(batch))
        }
    }

    impl NodePartBatches<'_> {
        /// Decode the next wave of `workers` consecutive spans on the load pool
        /// and buffer their batches in span order, folding each span's id bounds
        /// into the part's ascending check.
        fn fill_wave(&mut self) -> Result<()> {
            let end = (self.next_span + self.workers).min(self.spans.span_count());
            let mut tasks = Vec::with_capacity(end - self.next_span);
            for span in self.next_span..end {
                let reader = self.spans.reader(span)?;
                let (admission, decoded, graph) = (self.admission, self.decoded, self.graph);
                tasks.push(move || node_part_span(reader, admission, decoded, graph));
            }
            self.next_span = end;
            for result in relate_core::run_load_tasks(tasks) {
                let (bounds, batches) = result?;
                if let Some((first, last)) = bounds {
                    ascending(self.last_id, first)?;
                    self.last_id = Some(last);
                }
                self.ready.extend(batches);
            }
            Ok(())
        }
    }

    /// One span's decoded promoted batches, each with the transient lease that
    /// keeps its bytes charged until the hook consumes it.
    type SpanBatches = Vec<(RecordBatch, relate_core::TransientLease)>;

    /// The first and last id one span decoded, in file order.
    type SpanIdBounds = Option<(i64, i64)>;

    /// Decode one span of a parquet-wide node part: install each batch's rows
    /// in the compact records, hand the promoted columns back as the hook's
    /// projection, and return the span's first and last id for the part's
    /// cross-span order check.
    fn node_part_span(
        reader: ParquetRecordBatchReader,
        admission: &LoadAdmission,
        decoded: &Decoded,
        graph: &dyn relate_engine_api::GraphImport,
    ) -> Result<(SpanIdBounds, SpanBatches)> {
        let mut ids_source = admission.id_source();
        let mut bounds: Option<(i64, i64)> = None;
        let mut batches = Vec::new();
        for batch in reader {
            let batch = batch.map_err(|e| Error::storage(e.to_string()))?;
            let lease = relate_core::record_transient_lease(batch.get_array_memory_size() as u64);
            decoded.batch(batch.num_rows())?;
            let ids = ids_source.ids(&batch)?;
            if let (Some(first), Some(last)) = (ids.values().first(), ids.values().last()) {
                bounds = Some(match bounds {
                    Some((first_seen, _)) => (first_seen, *last),
                    None => (*first, *last),
                });
            }
            // The promoted keys are installed in the store's columns alone —
            // the compact records keep them stripped (ADR-1065).
            wide_node_rows(
                graph,
                admission,
                &batch,
                &ids,
                decoded,
                Some(admission.columns()),
            )?;
            batches.push((promoted_batch(&batch, admission.columns())?, lease));
        }
        Ok((bounds, batches))
    }

    /// Project one decoded node batch to the store's column-batch shape
    /// (ADR-1065 point 2): the `id` column first, the node label list second,
    /// then one nullable column per promoted key, renamed from its `p_<key>`
    /// shard column to the bare key the store answers by. The residual text
    /// stays out — it lives in the compact records.
    fn promoted_batch(
        batch: &RecordBatch,
        columns: &[(String, ColumnType)],
    ) -> Result<RecordBatch> {
        use arrow::datatypes::{Field, Schema};
        use std::sync::Arc;
        let head = wide::reserved_width(Kind::Node);
        // The wide node schema's second reserved column is the label list; the
        // store seals it under its own name so `labels(n)` reads the store.
        let mut fields = vec![
            batch.schema().field(0).clone(),
            batch.schema().field(1).clone(),
        ];
        let mut arrays = vec![
            std::sync::Arc::<dyn arrow::array::Array>::clone(batch.column(0)),
            std::sync::Arc::<dyn arrow::array::Array>::clone(batch.column(1)),
        ];
        for (j, (key, ty)) in columns.iter().enumerate() {
            if !super::store_promoted_column(key, *ty) {
                continue;
            }
            let field = batch.schema().field(head + j).clone();
            fields.push(Field::new(key, field.data_type().clone(), true));
            arrays.push(std::sync::Arc::<dyn arrow::array::Array>::clone(
                batch.column(head + j),
            ));
        }
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays)
            .map_err(|e| Error::storage(e.to_string()))
    }
}

/// Whether a promoted checkpoint column becomes a store column (ADR-1065):
/// a promoted key named `id` cannot (the store's own id column owns that
/// name), a promoted key named like the reserved label list cannot (the
/// store's sealed label column owns that name), and a vector column has no
/// promoted store kind, so all stay in the compact record — the one
/// predicate the store's column projection and the compact-record strip
/// share.
#[cfg(feature = "vortex-store")]
fn store_promoted_column(key: &str, ty: ColumnType) -> bool {
    key != "id" && key != wide::LABELS_FIELD && !matches!(ty, ColumnType::Vector(_))
}

#[cfg(test)]
mod tests;
