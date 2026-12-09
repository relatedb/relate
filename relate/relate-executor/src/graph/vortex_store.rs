//! The Vortex row-group property store (ADR-0734), behind the default-off
//! `vortex-store` gate (ADR-0703): one column source per node part, built at
//! restore from the parquet-wide shards, whose decoded row groups feed every
//! read shape. The source is the engine's [`PropertyColumns`] implementation
//! here — the point read, the scan chunk, the batch filter's zone check and
//! the aggregate fold reach it through that one engine-owned trait, never
//! through a Vortex-typed method.
//!
//! The source's retained bytes are charged to the memory counter and folded
//! into `structure_bytes`, and a commit's changed ids reach its serving gate
//! through the publication feed. The set and aggregate shapes do not route
//! through a store arm (ADR-0734 point 3): equality seeks run through the
//! lazy postings and the aggregate ladder through the postings walk and the
//! scan.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::AtomicU64;
#[cfg(feature = "test-hooks")]
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::{Arc, RwLock};

use arrow::record_batch::RecordBatch;
use relate_core::{Error, NodeId, Result, Value};

use super::prop_read::{ColumnGroup, PromotedCells, PropertyColumns, SealRow, ZoneGroup};
use super::{visible_version, Graph};

// The row-group column source (ADR-0734 step 30): built over RowGroupTables,
// charged and read by the loader and the per-group reads (steps 40-50).
mod column_source;
pub(crate) use column_source::ColumnSource;
mod columns;
// The loader's column-batch hook (ADR-0734 point 2) seals parts into it.
mod row_group;

use row_group::{PromotedKind, RowGroupTable, RowPatch};

/// The corrupt-chunk fault injection, used by a dependent crate's hard-error
/// tests (`test-hooks`).
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use row_group::with_column_decode_fault;

/// One row group per this many rows in the loader-sealed parts (ADR-0734
/// point 1), the measurement's `G`: pruning stays at row-group granularity
/// while the file grows only 2.5% beside the default writer's blocks.
const COLUMN_GROUP_ROWS: usize = 8192;

/// The row-group size the loader seals with: [`COLUMN_GROUP_ROWS`], or the
/// test override a dependent crate's tests set (`test-hooks`) so a test can
/// seal many small groups without staging 8192 rows each.
fn column_group_rows() -> usize {
    #[cfg(feature = "test-hooks")]
    if let Some(rows) = TEST_COLUMN_GROUP_ROWS.with(std::cell::Cell::get) {
        return rows;
    }
    COLUMN_GROUP_ROWS
}

#[cfg(feature = "test-hooks")]
thread_local! {
    static TEST_COLUMN_GROUP_ROWS: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// Run `f` with the loader sealing row groups of `rows` rows — the
/// `test-hooks` seam for a dependent crate's tests (`cfg(test)` items do not
/// exist across a crate boundary).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn with_column_group_rows<T>(rows: usize, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_COLUMN_GROUP_ROWS.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(TEST_COLUMN_GROUP_ROWS.with(|cell| cell.replace(Some(rows))));
    f()
}

/// The decoded-group cache's byte budget (ADR-0734 point 9): one bounded
/// cache over every part, so a read never holds a whole column and the
/// retained bytes are charged. Sized for a handful of decoded groups; the
/// read nodes that grow the access pattern revisit it.
const COLUMN_DECODE_CACHE_BUDGET: u64 = 1 << 23;

/// The Vortex column source as the engine's [`PropertyColumns`]: the source
/// itself plus the interned key ids the engine's kid-keyed contract needs,
/// and the loader's staged-part tally. The source owns its parts, row groups
/// and decoded caches; this wrapper only translates key ids and holds the
/// source behind an `Arc` the graph can share.
pub(crate) struct VortexColumns {
    source: Arc<ColumnSource>,
    /// `(kid, name)` per promoted key the source carries, in first-seen
    /// order. Attach interns every name, so a source key always has its id.
    key_ids: RwLock<Vec<(u32, Arc<str>)>>,
    /// How many Arrow batches the loader's column-batch hook received
    /// (ADR-0734 point 2) — the seam that proves the promoted columns
    /// reached the store as batches, never as `Node` values.
    #[cfg_attr(not(feature = "test-hooks"), allow(dead_code))]
    imported_batches: AtomicU64,
}

impl std::fmt::Debug for VortexColumns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VortexColumns")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl VortexColumns {
    /// A wrapper over `source`, interning every promoted key name through
    /// `intern` so the kid-keyed trait can answer.
    fn new(source: Arc<ColumnSource>, mut intern: impl FnMut(&str) -> u32) -> VortexColumns {
        let key_ids = source
            .keys()
            .into_iter()
            .map(|name| {
                let kid = intern(&name);
                (kid, name)
            })
            .collect();
        VortexColumns {
            source,
            key_ids: RwLock::new(key_ids),
            imported_batches: AtomicU64::new(0),
        }
    }

    /// The name of the key `kid` names, when the source carries it.
    fn name(&self, kid: u32) -> Option<Arc<str>> {
        self.key_ids
            .read()
            .unwrap()
            .iter()
            .find(|(id, _)| *id == kid)
            .map(|(_, name)| Arc::clone(name))
    }

    /// Register the keys of a newly staged `table`, interning any name the
    /// source had not carried yet.
    fn register_keys(&self, table: &RowGroupTable, mut intern: impl FnMut(&str) -> u32) {
        let mut key_ids = self.key_ids.write().unwrap();
        for name in table.column_names() {
            if key_ids.iter().any(|(_, known)| &**known == name) {
                continue;
            }
            let kid = intern(name);
            key_ids.push((kid, Arc::from(name)));
        }
    }

    /// Append one staged part and charge its compressed chunks.
    fn push_part(&self, table: RowGroupTable, intern: impl FnMut(&str) -> u32) {
        self.register_keys(&table, intern);
        self.source.push_table(table);
    }

    /// The underlying source — the loader and the tests' typed read.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn source(&self) -> &Arc<ColumnSource> {
        &self.source
    }
}

impl PropertyColumns for VortexColumns {
    fn point(&self, ts: u64, id: NodeId, kid: u32) -> Result<Option<Value>> {
        if !self.serves_at(ts) {
            return Ok(None);
        }
        let Some(name) = self.name(kid) else {
            return Ok(None);
        };
        self.source.point(id, &name)
    }

    fn row_keys(&self, ts: u64, id: NodeId) -> Result<Option<PromotedCells>> {
        if !self.serves_at(ts) {
            return Ok(None);
        }
        let Some(cells) = self.source.row_cells(id)? else {
            return Ok(None);
        };
        let key_ids = self.key_ids.read().unwrap();
        Ok(Some(
            cells
                .into_iter()
                .filter_map(|(name, value)| {
                    key_ids
                        .iter()
                        .find(|(_, known)| **known == *name)
                        .map(|(kid, _)| (*kid, value))
                })
                .collect(),
        ))
    }

    fn point_batch(
        &self,
        ts: u64,
        ids: &[NodeId],
        kid: u32,
        out: &mut [Option<Value>],
    ) -> Result<Vec<usize>> {
        let Some(name) = self.name(kid) else {
            out.fill(None);
            return Ok((0..ids.len()).collect());
        };
        if !self.serves_at(ts) {
            out.fill(None);
            return Ok((0..ids.len()).collect());
        }
        let mut uncovered = self.source.read_into(ids, &name, out)?;
        let unserved = self.source.unserved(ts, ids);
        for &index in &unserved {
            out[index] = None;
        }
        uncovered.extend(unserved);
        uncovered.sort_unstable();
        Ok(uncovered)
    }

    fn column(
        &self,
        ts: u64,
        ids: &[NodeId],
        kid: u32,
    ) -> Result<Option<crate::exec::chunk::Column>> {
        if !self.source.serves_batch(ts, ids) {
            return Ok(None);
        }
        let Some(name) = self.name(kid) else {
            return Ok(None);
        };
        self.source.chunk_column(ids, &name)
    }

    fn zone_groups(&self, ts: u64, ids: &[NodeId], kids: &[u32]) -> Result<Option<Vec<ZoneGroup>>> {
        let mut names = Vec::with_capacity(kids.len());
        for &kid in kids {
            let Some(name) = self.name(kid) else {
                return Ok(None);
            };
            names.push(name);
        }
        let refs: Vec<&str> = names.iter().map(|name| name.as_ref()).collect();
        let mut groups = self.source.zone_groups(ids, &refs)?;
        if !self.source.serves_batch(ts, ids) {
            for group in &mut groups {
                let bucket: Vec<NodeId> = group.indices.iter().map(|&index| ids[index]).collect();
                if !self.source.serves_batch(ts, &bucket) {
                    group.zones.fill(None);
                }
            }
        }
        Ok(Some(groups))
    }

    fn stream(
        &self,
        ts: u64,
        kids: &[u32],
        visit: &mut dyn FnMut(&ColumnGroup<'_>) -> Result<()>,
    ) -> Result<()> {
        let keys = self.key_ids.read().unwrap();
        let names: Vec<Arc<str>> = kids
            .iter()
            .filter_map(|kid| {
                keys.iter()
                    .find(|(known, _)| known == kid)
                    .map(|(_, name)| Arc::clone(name))
            })
            .collect();
        let refs: Vec<&str> = names.iter().map(|name| name.as_ref()).collect();
        self.source.stream_rows(ts, &refs, visit)
    }

    fn keys(&self) -> Vec<u32> {
        self.key_ids
            .read()
            .unwrap()
            .iter()
            .map(|(kid, _)| *kid)
            .collect()
    }

    fn carries(&self, kid: u32) -> bool {
        self.key_ids
            .read()
            .unwrap()
            .iter()
            .any(|(id, _)| *id == kid)
    }

    fn serves_at(&self, ts: u64) -> bool {
        ts >= self.source.base_ts()
    }

    fn on_publication(&self, ts: u64, ids: &[NodeId]) {
        self.source.commit_dirty(ts, ids);
    }

    fn seal(
        &self,
        ts: u64,
        decide: &mut dyn FnMut(NodeId, &[u32]) -> Result<SealRow>,
    ) -> Result<()> {
        // The cut is at or after the base snapshot the tier answers from.
        debug_assert!(self.serves_at(ts));
        let delta = self.source.delta();
        if delta.is_empty() {
            return Ok(());
        }
        // Group each changed id by the part that holds its base row; the rest
        // were created since the restore and have no base chunk.
        let mut by_part: BTreeMap<usize, Vec<(NodeId, u64)>> = BTreeMap::new();
        let mut unplaced: Vec<(NodeId, u64)> = Vec::new();
        for (id, stamp) in delta {
            match self.source.part_of(id) {
                Some(part) => by_part.entry(part).or_default().push((id, stamp)),
                None => unplaced.push((id, stamp)),
            }
        }
        // A created row has no base chunk; once its committed state at the cut
        // is the whole story, the live tier and the checkpoint file carry it,
        // so its delta entry is redundant.
        let mut dropped: Vec<(NodeId, u64)> = Vec::new();
        for (id, stamp) in unplaced {
            if !matches!(decide(id, &[])?, SealRow::Skip) {
                dropped.push((id, stamp));
            }
        }
        self.source.clear_delta(&dropped);
        for (sealed_parts, (part, entries)) in by_part.into_iter().enumerate() {
            if seal_fault_after().is_some_and(|after| sealed_parts == after) {
                return Err(Error::storage(
                    "vortex store: the seal fault hook refused this part",
                ));
            }
            let columns = self.source.part_columns(part);
            let kids: Vec<u32> = columns
                .iter()
                .map(|(name, _)| {
                    self.key_ids
                        .read()
                        .unwrap()
                        .iter()
                        .find(|(_, known)| &**known == name.as_str())
                        .map(|(kid, _)| *kid)
                        .expect("attach interns every column source key")
                })
                .collect();
            let kinds: Vec<PromotedKind> = columns.iter().map(|(_, kind)| *kind).collect();
            let mut patches: HashMap<NodeId, RowPatch> = HashMap::with_capacity(entries.len());
            let mut folded: Vec<(NodeId, u64)> = Vec::with_capacity(entries.len());
            for (id, stamp) in entries {
                match decide(id, &kids)? {
                    SealRow::Skip => {}
                    SealRow::Delete => {
                        patches.insert(id, None);
                        folded.push((id, stamp));
                    }
                    SealRow::Cells(cells) => {
                        // A committed cell that no longer fits the part's
                        // promoted kind (a legal schemaless type change) keeps
                        // the row in the delta: the compact record carries the
                        // value the base column cannot.
                        let fits = cells
                            .iter()
                            .zip(&kinds)
                            .all(|(cell, kind)| cell.as_ref().is_none_or(|v| cell_fits(*kind, v)));
                        if fits && cells.len() == kinds.len() {
                            patches.insert(id, Some(cells));
                            folded.push((id, stamp));
                        }
                    }
                }
            }
            if patches.is_empty() {
                continue;
            }
            self.source.seal_part(part, &patches)?;
            self.source.clear_delta(&folded);
        }
        Ok(())
    }

    fn retained_bytes(&self) -> u64 {
        self.source.structure_bytes()
    }

    fn take_pending_charge(&self) -> i64 {
        self.source.take_pending_charge()
    }
}

impl Graph {
    /// The attached column source's wrapper, when a source is attached.
    fn vortex_columns(&self) -> Option<&VortexColumns> {
        let columns = self.columns.get()?;
        (columns.as_ref() as &dyn std::any::Any).downcast_ref::<VortexColumns>()
    }

    /// The attached column source itself — the loader tests' typed read.
    #[cfg(test)]
    pub(crate) fn vortex_source(&self) -> Option<&Arc<ColumnSource>> {
        self.vortex_columns().map(VortexColumns::source)
    }

    /// Attach a row-group column source (ADR-0734) to this graph. The
    /// source's retained bytes — its parts' compressed chunks plus its
    /// decoded cache and delta — are charged to the memory counter, and
    /// `structure_bytes` folds the same term in, so `recompute_used`
    /// reproduces the charge. First attach wins; a second call leaves the
    /// installed source untouched and returns `false`.
    ///
    /// The source's promoted key names are interned here: a store-on restore
    /// may leave them out of the compact records, so no property row interns
    /// them, and every `kid`-keyed read must still resolve its name.
    #[cfg(test)]
    pub(crate) fn attach_column_source(&self, source: Arc<ColumnSource>) -> bool {
        let columns = Arc::new(VortexColumns::new(source, |name| {
            self.interner.intern(name)
        }));
        if self.columns.set(columns).is_err() {
            return false;
        }
        self.charge(self.column_source_structure_bytes() as i64);
        true
    }

    /// The loader's column-batch hook (ADR-0734 point 2): seal one
    /// parquet-wide node part's decoded Arrow batches into a row-group table
    /// and append it to the attached source — the source is created on the
    /// first part and grows part by part. The batches arrive in file order —
    /// the loader decodes the part's row groups on the load pool and hands
    /// them over as it goes — so the part is never held whole beside the
    /// table; the promoted columns never become `Node`/`PropertyMap` values
    /// here.
    pub(crate) fn stage_node_part(
        &self,
        batches: &mut dyn Iterator<Item = Result<RecordBatch>>,
    ) -> Result<()> {
        let Some(first) = batches.next() else {
            return Err(Error::storage(
                "the loader handed no column batches for a node part",
            ));
        };
        let first = first?;
        let schema = first.schema();
        // The first part creates the source (a store whose checkpoint carries
        // no parquet-wide node part has no base tier); later parts append.
        self.columns.get_or_init(|| {
            Arc::new(VortexColumns::new(
                Arc::new(ColumnSource::new(
                    Vec::new(),
                    COLUMN_DECODE_CACHE_BUDGET,
                    self.commit_ts(),
                )),
                |name| self.interner.intern(name),
            ))
        });
        #[cfg(feature = "test-hooks")]
        let counted = |n: u64| {
            if let Some(columns) = self.vortex_columns() {
                columns
                    .imported_batches
                    .fetch_add(n, AtomicOrdering::Relaxed);
            }
        };
        #[cfg(feature = "test-hooks")]
        counted(1);
        #[cfg(feature = "test-hooks")]
        let mut counted_rest = batches.inspect(|_| counted(1));
        #[cfg(feature = "test-hooks")]
        let rest: &mut dyn Iterator<Item = Result<RecordBatch>> = &mut counted_rest;
        #[cfg(not(feature = "test-hooks"))]
        let rest = batches;
        let table = RowGroupTable::from_arrow_batches(
            schema.as_ref(),
            std::iter::once(Ok(first)).chain(rest),
            column_group_rows(),
        )?;
        let columns = self.columns.get().expect("the source was just installed");
        let vortex = (columns.as_ref() as &dyn std::any::Any)
            .downcast_ref::<VortexColumns>()
            .expect("the import path installs a Vortex column source");
        vortex.push_part(table, |name| self.interner.intern(name));
        self.charge(columns.take_pending_charge());
        Ok(())
    }

    /// How many Arrow batches the loader's hook has received — the seam that
    /// proves the promoted columns reached the store as batches.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn imported_column_batches(&self) -> u64 {
        self.vortex_columns().map_or(0, |columns| {
            columns.imported_batches.load(AtomicOrdering::Relaxed)
        })
    }

    /// The compact record's own property key names for `id` at `ts`, without
    /// the attached column source's promoted keys merged in — the store-on
    /// loader tests' proof that a parquet-wide part's promoted keys were left
    /// to the source (ADR-0734 point 8). `None` when no row is visible.
    #[doc(hidden)]
    pub fn compact_prop_keys(&self, id: NodeId, ts: u64) -> Option<Vec<String>> {
        let vers = self.nodes.get(&id)?;
        let ver = visible_version(&vers, ts)?;
        Some(ver.live.props.keys_as_strings(&self.interner))
    }

    /// How many parts the attached column source holds — the loader tests'
    /// seam and a store-info reader; zero when none is attached.
    #[doc(hidden)]
    pub fn column_source_parts(&self) -> usize {
        self.vortex_columns()
            .map_or(0, |columns| columns.source.parts())
    }

    /// Whether the attached column source may answer every id at `ts` — the
    /// serving-gate tests' seam.
    #[cfg(test)]
    pub(crate) fn columnar_serves_batch(&self, ts: u64, ids: &[NodeId]) -> bool {
        self.vortex_columns()
            .is_none_or(|columns| columns.source.serves_batch(ts, ids))
    }

    /// The interned id of `name`, if a property or label of that name has
    /// been interned. The A/B harnesses map their name-keyed lookups through
    /// this boundary.
    #[doc(hidden)]
    pub fn interned_id(&self, name: &str) -> Option<u32> {
        self.interner.get_id(name)
    }

    /// The delta's resident bytes — the changed-id entries a seal keeps
    /// bounded (ADR-0734 point 6). Zero when no source is attached.
    #[cfg(feature = "vortex-store")]
    #[doc(hidden)]
    pub fn column_source_delta_bytes(&self) -> u64 {
        self.vortex_columns()
            .map_or(0, |columns| columns.source.delta_bytes())
    }

    /// The delta's entry count — the seam a sustained-write test asserts.
    #[cfg(feature = "vortex-store")]
    #[doc(hidden)]
    pub fn column_source_delta_rows(&self) -> usize {
        self.vortex_columns()
            .map_or(0, |columns| columns.source.delta_rows())
    }

    /// Fold the committed delta rows into rewritten base chunks at the
    /// checkpoint's cut `ts` (ADR-0734 point 6). The source groups its delta
    /// by part and asks [`Graph::seal_decision`] for each row's committed
    /// cells; a row a pin keeps an older version of, one a commit wrote after
    /// the cut, or one whose committed cell no longer fits the part's
    /// promoted kind stays in the delta and answers from the compact or live
    /// tier. The one entry point the checkpoint calls after its dump and
    /// version GC.
    #[cfg(feature = "vortex-store")]
    #[doc(hidden)]
    pub fn seal_column_delta(&self, ts: u64) -> Result<()> {
        let Some(columns) = self.columns() else {
            return Ok(());
        };
        let result = columns.seal(ts, &mut |id, kids| self.seal_decision(id, ts, kids));
        self.charge(columns.take_pending_charge());
        result
    }

    /// One delta row's fold answer, read once under the chain lock: the
    /// version visible at the cut `ts` — never the live version — when
    /// exactly one version exists and it is born at or before `ts`, as the
    /// cells its part writes. `Skip` keeps the row in the delta: a pin or a
    /// concurrent write left another version, or the row is not visible at
    /// the cut.
    fn seal_decision(&self, id: NodeId, ts: u64, kids: &[u32]) -> Result<SealRow> {
        // The chain lock is held for the whole decision, so the version that
        // proves readiness and the version the cells are read from are one.
        let Some(chain) = self.nodes.get(&id) else {
            // GC collected the row entirely: the base must drop it.
            return Ok(SealRow::Delete);
        };
        let mut versions = chain.iter();
        let Some(first) = versions.next() else {
            return Ok(SealRow::Skip);
        };
        if versions.next().is_some() {
            // A pin or a concurrent write left another version; never
            // overwrite a base row an older reader can still reach.
            return Ok(SealRow::Skip);
        }
        if first.xmax != 0 {
            // One tombstoned version: drop the base row when it is gone at
            // the cut, keep it when the delete is newer than the cut.
            return Ok(if first.xmax <= ts {
                SealRow::Delete
            } else {
                SealRow::Skip
            });
        }
        let Some(ver) = visible_version(&chain, ts) else {
            return Ok(SealRow::Skip);
        };
        Ok(SealRow::Cells(
            kids.iter().map(|&kid| ver.live.prop_by_id(kid)).collect(),
        ))
    }

    /// One attached group's decoded column values (`Value::Null` for an
    /// absent cell), or `None` when no source is attached or the part does
    /// not carry the key — the loader tests' read of the sealed table.
    #[doc(hidden)]
    pub fn column_source_group_values(
        &self,
        part: usize,
        key: &str,
        group: usize,
    ) -> Result<Option<Vec<Value>>> {
        let Some(columns) = self.vortex_columns() else {
            return Ok(None);
        };
        let Some(column) = columns.source.column(part, key, group)? else {
            return Ok(None);
        };
        Ok(Some(
            (0..column.len()).map(|row| column.value_at(row)).collect(),
        ))
    }
}

fn vortex_error(error: impl std::fmt::Display) -> Error {
    Error::storage(format!("vortex store: {error}"))
}

/// Whether a committed cell fits the part's promoted column kind: only the
/// exact type folds; any other value — a legal schemaless type change — is
/// left in the row's compact record, which carries the value the base column
/// cannot.
fn cell_fits(kind: PromotedKind, value: &Value) -> bool {
    matches!(
        (kind, value),
        (PromotedKind::Int, Value::Int(_))
            | (PromotedKind::Float, Value::Float(_))
            | (PromotedKind::Bool, Value::Bool(_))
            | (PromotedKind::Utf8, Value::String(_))
    )
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    /// How many parts a seal rewrites before it refuses — the fault
    /// injection the crash and mid-seal tests set (`None` = never).
    static SEAL_FAULT_AFTER: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "test-hooks"))]
fn seal_fault_after() -> Option<usize> {
    SEAL_FAULT_AFTER.with(std::cell::Cell::get)
}

/// A production build injects no seal fault.
#[cfg(not(any(test, feature = "test-hooks")))]
fn seal_fault_after() -> Option<usize> {
    None
}

/// Run `f` with the seal refusing after it rewrote `parts` parts — the
/// fault injection of the crash-consistency tests (`test-hooks` for a
/// dependent crate's tests; `cfg(test)` items do not exist across a crate
/// boundary).
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn with_seal_fault_after<T>(parts: usize, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SEAL_FAULT_AFTER.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(SEAL_FAULT_AFTER.with(|cell| cell.replace(Some(parts))));
    f()
}

#[cfg(test)]
mod account_tests;
#[cfg(test)]
mod drop_compact_tests;
#[cfg(test)]
mod promoted_key_tests;
#[cfg(test)]
mod reader_tests;
#[cfg(test)]
mod readers_tests;
#[cfg(test)]
mod seal_tests;
#[cfg(test)]
mod test_table;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod write_tests;
