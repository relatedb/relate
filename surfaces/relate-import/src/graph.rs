//! The spill-backed graph the checkpoint codec dumps (ADR-0724). Nodes get
//! dense ids in input order; a fixed-width index record per row points at
//! its property bytes in an append-only file, so a row read is one window
//! hit. Catalog state (theater, indexes) is delegated to an empty engine
//! graph, so the checkpoint image is exactly what the engine writes.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use relate_catalog::{ConstraintDef, IndexDef};
use relate_core::{Error, Node, NodeId, PropertyMap, RelId, Relationship, Result, Value};
#[cfg(test)]
use relate_engine_api::FlatShape;
use relate_engine_api::{
    legacy_property_encoding, props_json, CheckpointDirty, CheckpointDirtyMarks, CheckpointTheater,
    GraphExport, IndexDetailSpec, IndexKindSpec, PromotedStats, RedoOp,
};
use relate_executor::Graph;
use relate_model::EntityKind;
use rustc_hash::FxHashMap;

use crate::codec::{decode, encode, to_u32, Cursor};
use crate::spill::{SpillReader, SpillWriter};
use crate::stats::{Bucket, TableStats};

/// The one commit the import's store carries: the schema entries and the
/// checkpoint are written at it.
const IMPORT_COMMIT_TS: u64 = 1;
const NO_PROPS: u64 = u64::MAX;
const NODE_REC: usize = 16;
const REL_REC: usize = 32;

#[derive(Default)]
struct Interner {
    ids: FxHashMap<String, u32>,
    names: Vec<String>,
}

impl Interner {
    fn id(&mut self, name: &str) -> u32 {
        if let Some(id) = self.ids.get(name) {
            return *id;
        }
        let id = to_u32(self.names.len());
        self.ids.insert(name.to_string(), id);
        self.names.push(name.to_string());
        id
    }
}

pub struct GraphBuilder {
    keys: Interner,
    label_sets: FxHashMap<Vec<String>, u32>,
    label_list: Vec<Arc<Vec<String>>>,
    types: Interner,
    node_idx: SpillWriter,
    node_props: SpillWriter,
    rel_idx: SpillWriter,
    rel_props: SpillWriter,
    nodes: i64,
    rels: i64,
    scratch: Vec<u8>,
    key_ids: Vec<u32>,
    node_stats: TableStats,
    rel_stats: TableStats,
}

fn io(e: std::io::Error) -> Error {
    Error::storage(format!("import spill failed: {e}"))
}

/// Encode `props` (a length prefix, the count, then an interned key id and
/// the value per property) through `scratch` and append the record to
/// `spill`, returning its offset, or `NO_PROPS` for an empty slice. The one
/// home of the property-record framing for nodes and relationships.
fn append_props(
    keys: &mut Interner,
    scratch: &mut Vec<u8>,
    key_ids: &mut Vec<u32>,
    spill: &mut SpillWriter,
    stats: &mut Bucket,
    props: &[(&str, Value)],
) -> Result<u64> {
    if props.is_empty() {
        return Ok(NO_PROPS);
    }
    scratch.clear();
    key_ids.clear();
    scratch.extend_from_slice(&0u32.to_le_bytes());
    scratch.extend_from_slice(&to_u32(props.len()).to_le_bytes());
    for (key, value) in props {
        let id = keys.id(key);
        key_ids.push(id);
        scratch.extend_from_slice(&id.to_le_bytes());
        encode(value, scratch);
    }
    let len = to_u32(scratch.len() - 4);
    scratch[..4].copy_from_slice(&len.to_le_bytes());
    // A key named twice in one row reads back as its last value (the decode
    // keeps the last), so only its last occurrence counts (ADR-0802).
    for (at, (_, value)) in props.iter().enumerate() {
        if !key_ids[at + 1..].contains(&key_ids[at]) {
            stats.value(key_ids[at], value);
        }
    }
    spill.append(scratch).map_err(io)
}

impl GraphBuilder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            keys: Interner::default(),
            label_sets: FxHashMap::default(),
            label_list: Vec::new(),
            types: Interner::default(),
            node_idx: SpillWriter::new().map_err(io)?,
            node_props: SpillWriter::new().map_err(io)?,
            rel_idx: SpillWriter::new().map_err(io)?,
            rel_props: SpillWriter::new().map_err(io)?,
            nodes: 0,
            rels: 0,
            scratch: Vec::new(),
            key_ids: Vec::new(),
            node_stats: TableStats::default(),
            rel_stats: TableStats::default(),
        })
    }

    /// Add a node, returning its dense id.
    pub fn add_node(&mut self, labels: &[String], props: &[(&str, Value)]) -> Result<NodeId> {
        let set = match self.label_sets.get(labels) {
            Some(id) => *id,
            None => {
                let id = to_u32(self.label_list.len());
                self.label_list.push(Arc::new(labels.to_vec()));
                self.label_sets.insert(labels.to_vec(), id);
                id
            }
        };
        let stats = self.node_stats.bucket(self.nodes);
        stats.row();
        let off = append_props(
            &mut self.keys,
            &mut self.scratch,
            &mut self.key_ids,
            &mut self.node_props,
            stats,
            props,
        )?;
        let mut rec = [0u8; NODE_REC];
        rec[..4].copy_from_slice(&set.to_le_bytes());
        rec[8..].copy_from_slice(&off.to_le_bytes());
        self.node_idx.append(&rec).map_err(io)?;
        self.nodes += 1;
        Ok(self.nodes - 1)
    }

    pub fn add_rel(
        &mut self,
        start: NodeId,
        end: NodeId,
        rel_type: &str,
        props: &[(&str, Value)],
    ) -> Result<RelId> {
        let ty = self.types.id(rel_type);
        let stats = self.rel_stats.bucket(self.rels);
        stats.row();
        let off = append_props(
            &mut self.keys,
            &mut self.scratch,
            &mut self.key_ids,
            &mut self.rel_props,
            stats,
            props,
        )?;
        let mut rec = [0u8; REL_REC];
        rec[..8].copy_from_slice(&start.to_le_bytes());
        rec[8..16].copy_from_slice(&end.to_le_bytes());
        rec[16..20].copy_from_slice(&ty.to_le_bytes());
        rec[24..].copy_from_slice(&off.to_le_bytes());
        self.rel_idx.append(&rec).map_err(io)?;
        self.rels += 1;
        Ok(self.rels - 1)
    }

    /// Seal the spill files and attach the schema entries (ADR-0724).
    ///
    /// `graph_type` is installed first, without validating rows: the run has
    /// already made every one conform (ADR-0751).
    pub fn finish(self, indexes: Vec<IndexDef>, graph_type: Option<&str>) -> Result<ImportGraph> {
        let catalog = install_schema(graph_type, indexes)?;
        let key_rank = key_ranks(&self.keys.names);
        Ok(ImportGraph {
            keys: self.keys.names,
            key_rank,
            label_list: self.label_list,
            types: self.types.names,
            node_idx: self.node_idx.finish().map_err(io)?,
            node_props: self.node_props.finish().map_err(io)?,
            rel_idx: self.rel_idx.finish().map_err(io)?,
            rel_props: self.rel_props.finish().map_err(io)?,
            nodes: self.nodes,
            rels: self.rels,
            node_stats: self.node_stats,
            rel_stats: self.rel_stats,
            catalog,
            fault: Mutex::new(None),
        })
    }
}

pub struct ImportGraph {
    keys: Vec<String>,
    /// Each interned key's position among all keys by name.
    key_rank: Vec<u32>,
    label_list: Vec<Arc<Vec<String>>>,
    types: Vec<String>,
    node_idx: SpillReader,
    node_props: SpillReader,
    rel_idx: SpillReader,
    rel_props: SpillReader,
    nodes: i64,
    rels: i64,
    node_stats: TableStats,
    rel_stats: TableStats,
    catalog: Graph,
    /// The first spill read or decode failure: the export trait answers
    /// `Option`, so a failure is latched here and the publish step fails the
    /// run on it instead of the checkpoint silently skipping the record.
    fault: Mutex<Option<String>>,
}

/// Each name's position in the sorted order of `names`.
fn key_ranks(names: &[String]) -> Vec<u32> {
    let mut order: Vec<usize> = (0..names.len()).collect();
    order.sort_by(|a, b| names[*a].cmp(&names[*b]));
    let mut rank = vec![0; names.len()];
    for (position, key) in order.into_iter().enumerate() {
        rank[key] = to_u32(position);
    }
    rank
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}
fn i64_at(b: &[u8], at: usize) -> i64 {
    i64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

impl ImportGraph {
    /// Latch the first failure and answer `None`.
    fn fail<T>(&self, what: String) -> Option<T> {
        self.fault
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_or_insert(what);
        None
    }

    /// The first spill failure seen while the checkpoint read the graph.
    pub fn fault(&self) -> Option<String> {
        self.fault.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn read(&self, reader: &SpillReader, off: u64, buf: &mut [u8], what: &str) -> Option<()> {
        reader
            .read(off, buf)
            .map_err(|e| self.fail::<()>(format!("{what}: {e}")))
            .ok()
    }

    fn decode_props(&self, reader: &SpillReader, off: u64) -> Option<Arc<PropertyMap>> {
        // (key rank, name, value): the rank is the key's position among all
        // keys by name, so the record sorts by an integer compare, not a
        // string one; a repeated key stays adjacent in its original order
        // (the sort is stable), which `from_entries` resolves last-wins.
        let mut ranked: Vec<(u32, String, Value)> = Vec::new();
        if off != NO_PROPS {
            let mut len = [0u8; 4];
            self.read(reader, off, &mut len, "property record length")?;
            let mut body = vec![0u8; u32::from_le_bytes(len) as usize];
            self.read(reader, off + 4, &mut body, "property record")?;
            let mut cur = Cursor::new(&body);
            let Some(n) = cur.u32() else {
                return self.fail("a truncated property record".into());
            };
            for _ in 0..n {
                let Some(id) = cur.u32() else {
                    return self.fail("a truncated property record".into());
                };
                let Some(key) = self.keys.get(id as usize).cloned() else {
                    return self.fail("a property record names an unknown key".into());
                };
                let Some(value) = decode(&mut cur) else {
                    return self.fail(format!("a truncated or unknown value for '{key}'"));
                };
                ranked.push((self.key_rank[id as usize], key, value));
            }
        }
        ranked.sort_by_key(|(rank, _, _)| *rank);
        // Sized to the slot count the map fits to, so building it from the
        // vector does not reallocate (ADR-0534's fitted capacity).
        // A property-less row reserves nothing (`next_power_of_two(0)` is 1).
        let slots = if ranked.is_empty() {
            0
        } else {
            ranked.len().next_power_of_two()
        };
        let mut entries = Vec::with_capacity(slots);
        entries.extend(ranked.into_iter().map(|(_, key, value)| (key, value)));
        Some(Arc::new(PropertyMap::from_entries(entries)))
    }
}

impl GraphExport for ImportGraph {
    fn commit_ts(&self) -> u64 {
        IMPORT_COMMIT_TS
    }
    fn next_node_id(&self) -> i64 {
        self.nodes
    }
    fn next_rel_id(&self) -> i64 {
        self.rels
    }
    fn live_node_count(&self) -> usize {
        self.nodes as usize
    }
    fn checkpoint_dirty(&self) -> CheckpointDirty {
        CheckpointDirty::default()
    }
    fn all_node_ids_at(&self, _ts: u64) -> Vec<NodeId> {
        (0..self.nodes).collect()
    }
    fn all_rel_ids_at(&self, _ts: u64) -> Vec<RelId> {
        (0..self.rels).collect()
    }
    fn node_at(&self, id: NodeId, _ts: u64) -> Option<Node> {
        if !(0..self.nodes).contains(&id) {
            return None;
        }
        let mut rec = [0u8; NODE_REC];
        self.read(
            &self.node_idx,
            id as u64 * NODE_REC as u64,
            &mut rec,
            "node record",
        )?;
        let Some(labels) = self.label_list.get(u32_at(&rec, 0) as usize) else {
            return self.fail(format!("node {id} names an unknown label set"));
        };
        let labels = Arc::clone(labels);
        let properties = self.decode_props(&self.node_props, u64_at(&rec, 8))?;
        Some(Node {
            id,
            labels,
            properties,
        })
    }
    fn rel_at(&self, id: RelId, _ts: u64) -> Option<Relationship> {
        if !(0..self.rels).contains(&id) {
            return None;
        }
        let mut rec = [0u8; REL_REC];
        self.read(
            &self.rel_idx,
            id as u64 * REL_REC as u64,
            &mut rec,
            "relationship record",
        )?;
        let Some(rel_type) = self.types.get(u32_at(&rec, 16) as usize).cloned() else {
            return self.fail(format!("relationship {id} names an unknown type"));
        };
        let properties = self.decode_props(&self.rel_props, u64_at(&rec, 24))?;
        Some(Relationship {
            id,
            start: i64_at(&rec, 0),
            end: i64_at(&rec, 8),
            rel_type,
            properties,
        })
    }
    fn node_checkpoint_bytes(&self, _id: NodeId, _ts: u64) -> Result<Option<u64>> {
        Ok(None)
    }
    fn rel_checkpoint_bytes(&self, _id: RelId, _ts: u64) -> Result<Option<u64>> {
        Ok(None)
    }
    fn named_indexes(&self) -> Vec<IndexDef> {
        self.catalog.named_indexes()
    }
    fn named_constraints(&self) -> Vec<ConstraintDef> {
        self.catalog.named_constraints()
    }
    fn checkpoint_theater_for_write(&self) -> Result<CheckpointTheater> {
        self.catalog.checkpoint_theater_for_write()
    }
    fn graph_type_spec(&self) -> Result<Option<String>> {
        GraphExport::graph_type_spec(&self.catalog)
    }
    fn catalog_ddl(&self) -> Vec<String> {
        GraphExport::catalog_ddl(&self.catalog)
    }
    fn promoted_column_stats(&self, kind: EntityKind, ids: Range<i64>) -> Option<PromotedStats> {
        match kind {
            EntityKind::Node => self.node_stats.range(ids, self.nodes, &self.keys),
            EntityKind::Relationship => self.rel_stats.range(ids, self.rels, &self.keys),
        }
    }
}

impl CheckpointDirtyMarks for ImportGraph {
    fn take_checkpoint_dirty(&self) -> CheckpointDirty {
        CheckpointDirty::default()
    }
    fn merge_checkpoint_dirty(&self, _dirty: &CheckpointDirty) {}
}

/// The catalog the import commits: `graph_type` installed first, without
/// validating rows (the run already made every one conform, ADR-0751), then
/// each index as the pair `CREATE INDEX` records (`CreateIndex` plus
/// `CatalogIndexDetail`) — a bare catalog row is ignored by the planner.
fn install_schema(graph_type: Option<&str>, indexes: Vec<IndexDef>) -> Result<Graph> {
    let catalog = Graph::default();
    if let Some(spec) = graph_type {
        catalog.install_graph_type(spec)?;
    }
    let ops = indexes.into_iter().flat_map(index_ops).collect();
    catalog.apply_redo(ops, IMPORT_COMMIT_TS)?;
    Ok(catalog)
}

/// The two redo ops that register one range index.
fn index_ops(def: IndexDef) -> [RedoOp; 2] {
    let detail = IndexDetailSpec {
        kind: IndexKindSpec::Range,
        relationship: false,
        labels: vec![def.label.clone()],
        properties: vec![def.property.clone()],
        with_properties: Vec::new(),
    };
    [
        RedoOp::CreateIndex {
            property: legacy_property_encoding(&def.property, IndexKindSpec::Range, &def.name),
            name: def.name.clone(),
            label: def.label,
        },
        RedoOp::CatalogIndexDetail {
            name: def.name,
            detail,
            options: props_json(&BTreeMap::new()),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spill_read_failure_is_latched_not_skipped() {
        let mut b = GraphBuilder::new().unwrap();
        b.add_node(&["P".to_string()], &[("n", Value::Int(1))])
            .unwrap();
        let g = b.finish(Vec::new(), None).unwrap();
        assert!(g.node_at(0, 0).is_some() && g.fault().is_none());
        // a property offset past the end of the spill: unreadable
        assert!(g.decode_props(&g.node_props, 1 << 40).is_none());
        assert!(g.fault().is_some_and(|f| f.contains("property record")));
    }

    /// The oracle: the writer's own row-walk fold over the same rows
    /// (ADR-0802), so the hint is checked against the rule it must equal.
    fn walked(g: &ImportGraph, kind: EntityKind, ids: Range<i64>) -> PromotedStats {
        let mut out = PromotedStats::default();
        for id in ids {
            let props = match kind {
                EntityKind::Node => g.node_at(id, 0).map(|n| n.properties),
                EntityKind::Relationship => g.rel_at(id, 0).map(|r| r.properties),
            };
            if let Some(props) = props {
                out.observe_row(props.iter(), FlatShape::of_value);
            }
        }
        out
    }

    #[test]
    fn promoted_column_stats_equal_a_walk_over_the_same_rows() {
        let mut b = GraphBuilder::new().unwrap();
        let rows = crate::stats::BUCKET * 2 + 37;
        for i in 0..rows {
            let mut props: Vec<(&str, Value)> = vec![("always", Value::Int(i))];
            if i % 3 == 0 {
                props.push(("third", Value::String("x".into())));
            }
            if i % 5 == 0 {
                props.push(("mixed", Value::Int(i)));
            } else if i % 5 == 1 {
                props.push(("mixed", Value::String("s".into())));
            }
            if i % 11 == 0 {
                props.push(("listy", Value::List(Arc::new(vec![Value::Int(1)]))));
            }
            if i % 13 == 0 {
                // a key named twice in a row: the last value is the row's
                props.push(("dup", Value::Int(i)));
                props.push(("dup", Value::String("last".into())));
            }
            b.add_node(&["P".to_string()], &props).unwrap();
        }
        for i in 0..rows - 1 {
            b.add_rel(i, i + 1, "R", &[("w", Value::Float(i as f64))])
                .unwrap();
        }
        let g = b.finish(Vec::new(), None).unwrap();
        let end = crate::stats::BUCKET;
        for (kind, count) in [
            (EntityKind::Node, rows),
            (EntityKind::Relationship, rows - 1),
        ] {
            for range in [
                0..end,
                end..2 * end,
                0..2 * end,
                2 * end..count + 500,
                0..count,
            ] {
                let hint = g
                    .promoted_column_stats(kind, range.clone())
                    .unwrap_or_else(|| panic!("{kind:?} {range:?} aligned"));
                assert_eq!(hint, walked(&g, kind, range.clone()), "{kind:?} {range:?}");
            }
            // A range cutting a bucket is not answered: the writer walks.
            assert!(g.promoted_column_stats(kind, 1..end).is_none());
            assert!(g.promoted_column_stats(kind, 0..end - 1).is_none());
        }
    }

    #[test]
    fn a_range_holding_a_vector_is_left_to_the_writers_walk() {
        use relate_core::VectorCoordKind;
        use relate_model::VectorCoords;
        // The writer's codec decides a vector column (kind, family, dim),
        // which the importer's fold does not, so it must not answer.
        let mut b = GraphBuilder::new().unwrap();
        for i in 0..4 {
            let v = Value::vector(
                VectorCoordKind::Float32,
                VectorCoords::F32(Arc::from(vec![0.5f32, i as f32])),
            );
            b.add_node(&["P".to_string()], &[("emb", v)]).unwrap();
        }
        let g = b.finish(Vec::new(), None).unwrap();
        assert!(g.promoted_column_stats(EntityKind::Node, 0..1024).is_none());
        assert!(g.promoted_column_stats(EntityKind::Node, 0..4).is_none());
    }
}
