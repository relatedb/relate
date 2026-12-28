use std::collections::{BTreeMap, BTreeSet};

use relate_model::folder_codec::{
    CheckAnswer, CodecError, CodecGraph, CodecInfo, CodecNode, CodecOntology, CodecRel, CodecState,
    DecodeInput, Decoded, EncodeGraph, EncodeInput, EncodeNode, Encoded, FolderCodec,
    FolderCodecError, FolderFile, FolderPatch, GraphDelta, IncrementalEncodeInput,
    IncrementalEncoded, IncrementalPrepare, IncrementalPrepareInput, NodeKey, RefusalPoint,
};
use relate_model::{CypherValue, IndexMap};

type OutgoingRel<'a> = (&'a str, &'a str, &'a IndexMap<String, CypherValue>);

const EXTENSION: &str = ".node.json";
const FILE_EXTENSION: &str = match EXTENSION.as_bytes() {
    [b'.', ..] => EXTENSION.split_at(1).1,
    _ => panic!("EXTENSION must start with '.'"),
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IncrementalMode {
    Disabled,
    #[cfg(test)]
    Enabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JsonFormat {
    Pretty,
    Compact,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Fault {
    None,
    #[cfg(test)]
    DropProperty {
        prop: &'static str,
    },
    #[cfg(test)]
    DropNode {
        key: &'static str,
    },
    #[cfg(test)]
    DivergeIncremental,
    #[cfg(test)]
    AdmitInvalidCommit,
}

impl Fault {
    fn drops_prop(&self, prop: &str) -> bool {
        match self {
            #[cfg(test)]
            Self::DropProperty { prop: target } => prop == *target,
            _ => {
                let _ = prop;
                false
            }
        }
    }

    fn drops_node(&self, key: &str) -> bool {
        match self {
            #[cfg(test)]
            Self::DropNode { key: target } => key == *target,
            _ => {
                let _ = key;
                false
            }
        }
    }

    fn diverges_incremental(&self) -> bool {
        match self {
            #[cfg(test)]
            Self::DivergeIncremental => true,
            _ => false,
        }
    }

    fn admits_invalid_commit(&self) -> bool {
        match self {
            #[cfg(test)]
            Self::AdmitInvalidCommit => true,
            _ => false,
        }
    }
}

/// Deterministic in-engine JSON folder codec shared by crash and round-trip verification suites.
#[derive(Clone, Debug)]
pub struct SyntheticJsonCodec {
    info: CodecInfo,
    incremental: IncrementalMode,
    fault: Fault,
}

impl Default for SyntheticJsonCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl SyntheticJsonCodec {
    /// Creates a healthy commit-gated synthetic JSON folder codec.
    pub fn new() -> Self {
        Self::configured(RefusalPoint::Commit, IncrementalMode::Disabled, Fault::None)
    }

    fn configured(refusal_point: RefusalPoint, incremental: IncrementalMode, fault: Fault) -> Self {
        Self {
            info: CodecInfo {
                file_extensions: vec![FILE_EXTENSION.to_string()],
                refusal_point,
                ..CodecInfo::new("synthetic-json", "0.1.0")
            },
            incremental,
            fault,
        }
    }

    fn node_key(node: &EncodeNode) -> Result<String, CodecError> {
        let raw = match node.props.get("name") {
            Some(CypherValue::Str(name)) if !name.is_empty() => name.as_str(),
            _ => {
                return Err(CodecError::unsupported(
                    "every node requires a non-empty string 'name' property",
                ));
            }
        };
        if raw
            .split('/')
            .any(|seg| seg.is_empty() || seg.starts_with('.'))
        {
            return Err(CodecError::unsupported(format!(
                "node 'name' contains an invalid path segment: '{raw}'"
            )));
        }
        let label = node
            .labels
            .first()
            .map(String::as_str)
            .filter(|l| !l.is_empty())
            .ok_or_else(|| CodecError::unsupported("every node requires at least one label"))?;
        let stem = raw.replace(':', "_");
        Ok(format!("{label}/{stem}"))
    }

    fn admit_node(node: &EncodeNode) -> Result<String, CodecError> {
        if node.labels.iter().any(|l| l == "Forbidden") {
            return Err(CodecError::unsupported("label :Forbidden is not supported"));
        }
        Self::node_key(node)
    }

    fn key_path(key: &str) -> String {
        format!("{key}{EXTENSION}")
    }

    fn encode_value(value: &CypherValue) -> Result<serde_json::Value, CodecError> {
        match value {
            CypherValue::Str(s) => Ok(serde_json::Value::String(s.clone())),
            CypherValue::Int(i) => Ok(serde_json::Value::Number((*i).into())),
            CypherValue::Bool(b) => Ok(serde_json::Value::Bool(*b)),
            other => Err(CodecError::unsupported(format!(
                "unsupported property value {other:?}"
            ))),
        }
    }

    fn decode_value(value: &serde_json::Value) -> Result<CypherValue, CodecError> {
        match value {
            serde_json::Value::String(s) => Ok(CypherValue::Str(s.clone())),
            serde_json::Value::Number(n) => n
                .as_i64()
                .map(CypherValue::Int)
                .ok_or_else(|| CodecError::malformed("expected i64 number")),
            serde_json::Value::Bool(b) => Ok(CypherValue::Bool(*b)),
            _ => Err(CodecError::malformed("unsupported json value")),
        }
    }

    fn render_node(
        &self,
        node: &EncodeNode,
        rels: &[OutgoingRel<'_>],
        format: JsonFormat,
    ) -> Result<Vec<u8>, CodecError> {
        let mut props = BTreeMap::new();
        for (k, v) in &node.props {
            if self.fault.drops_prop(k) {
                continue;
            }
            props.insert(k.clone(), Self::encode_value(v)?);
        }
        let rel_rows: Vec<serde_json::Value> = rels
            .iter()
            .map(|(rel_type, end_key, rel_props)| {
                let mut rp = BTreeMap::new();
                for (k, v) in *rel_props {
                    rp.insert(k.clone(), Self::encode_value(v)?);
                }
                Ok(serde_json::json!({
                    "type": rel_type,
                    "to": end_key,
                    "props": rp,
                }))
            })
            .collect::<Result<_, CodecError>>()?;
        let doc = serde_json::json!({
            "labels": node.labels,
            "props": props,
            "rels": rel_rows,
        });
        let encoded = match format {
            JsonFormat::Compact => serde_json::to_vec(&doc),
            JsonFormat::Pretty => serde_json::to_vec_pretty(&doc),
        };
        encoded.map_err(|e| CodecError::malformed(format!("serialize node: {e}")))
    }

    fn encode_full(
        &self,
        existing_paths: &BTreeSet<String>,
        graph: &EncodeGraph,
        format: JsonFormat,
    ) -> Result<Encoded, FolderCodecError> {
        let mut id_to_key = BTreeMap::new();
        let mut desired_paths = BTreeSet::new();
        let mut keys = Vec::new();
        for node in &graph.nodes {
            let key = Self::admit_node(node)?;
            let path = Self::key_path(&key);
            if !desired_paths.insert(path) {
                return Err(CodecError::unsupported(format!("duplicate node key '{key}'")).into());
            }
            if node.key.as_deref() != Some(key.as_str()) {
                keys.push(NodeKey {
                    id: node.id,
                    key: key.clone(),
                });
            }
            id_to_key.insert(node.id, key);
        }

        let mut rels_by_start: BTreeMap<i64, Vec<OutgoingRel<'_>>> = BTreeMap::new();
        for rel in &graph.rels {
            let end_key = id_to_key
                .get(&rel.end)
                .ok_or_else(|| CodecError::malformed("dangling rel end"))?;
            if self.fault.drops_node(end_key) {
                continue;
            }
            rels_by_start.entry(rel.start).or_default().push((
                rel.rel_type.as_str(),
                end_key.as_str(),
                &rel.props,
            ));
        }

        let mut writes = Vec::new();
        for node in &graph.nodes {
            let key = &id_to_key[&node.id];
            let path = Self::key_path(key);
            if self.fault.drops_node(key) {
                desired_paths.remove(&path);
                continue;
            }
            let mut rels = rels_by_start.remove(&node.id).unwrap_or_default();
            rels.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
            let bytes = self.render_node(node, &rels, format)?;
            writes.push(FolderFile { path, bytes });
        }
        writes.sort_by(|a, b| a.path.cmp(&b.path));
        let deletes: Vec<String> = existing_paths
            .iter()
            .filter(|path| !desired_paths.contains(*path))
            .cloned()
            .collect();
        Ok(Encoded {
            patch: FolderPatch {
                writes,
                deletes,
                keys,
            },
            state: CodecState::default(),
        })
    }
}

impl FolderCodec for SyntheticJsonCodec {
    fn info(&self) -> &CodecInfo {
        &self.info
    }

    fn select(
        &self,
        paths: &[String],
        _ontology: Option<&CodecOntology>,
    ) -> Result<Vec<String>, FolderCodecError> {
        Ok(paths
            .iter()
            .filter(|p| p.ends_with(EXTENSION))
            .cloned()
            .collect())
    }

    fn decode(&self, input: DecodeInput<'_>) -> Result<Decoded, FolderCodecError> {
        let mut graph = CodecGraph::default();
        for file in input.files {
            let key = file
                .path
                .strip_suffix(EXTENSION)
                .ok_or_else(|| CodecError::malformed("bad extension"))?
                .to_string();
            let doc: serde_json::Value = serde_json::from_slice(&file.bytes)
                .map_err(|e| CodecError::malformed(format!("{}: {e}", file.path)))?;
            let labels: Vec<String> = doc["labels"]
                .as_array()
                .ok_or_else(|| CodecError::malformed("labels array"))?
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| CodecError::malformed("label str"))
                })
                .collect::<Result<_, _>>()?;
            let mut props = IndexMap::new();
            for (k, v) in doc["props"]
                .as_object()
                .ok_or_else(|| CodecError::malformed("props object"))?
            {
                props.insert(k.clone(), Self::decode_value(v)?);
            }
            graph.nodes.push(CodecNode {
                key: key.clone(),
                labels,
                props,
            });
            let rels = doc["rels"]
                .as_array()
                .ok_or_else(|| CodecError::malformed("rels array"))?;
            for rel in rels {
                let rel_type = rel["type"]
                    .as_str()
                    .ok_or_else(|| CodecError::malformed("rel type"))?
                    .to_string();
                let end = rel["to"]
                    .as_str()
                    .ok_or_else(|| CodecError::malformed("rel to"))?
                    .to_string();
                let mut rprops = IndexMap::new();
                for (k, v) in rel["props"]
                    .as_object()
                    .ok_or_else(|| CodecError::malformed("rel props object"))?
                {
                    rprops.insert(k.clone(), Self::decode_value(v)?);
                }
                graph.rels.push(CodecRel {
                    rel_type,
                    start: key.clone(),
                    end,
                    props: rprops,
                });
            }
        }
        Ok(Decoded {
            graph,
            state: CodecState::default(),
        })
    }

    fn encode(&self, input: EncodeInput<'_>) -> Result<Encoded, FolderCodecError> {
        let existing: BTreeSet<String> = input.files.iter().map(|f| f.path.clone()).collect();
        self.encode_full(&existing, input.graph, JsonFormat::Pretty)
    }

    fn prepare_incremental_encode(
        &self,
        _input: IncrementalPrepareInput<'_>,
    ) -> Result<IncrementalPrepare, FolderCodecError> {
        match self.incremental {
            IncrementalMode::Disabled => Ok(IncrementalPrepare::Declined),
            #[cfg(test)]
            IncrementalMode::Enabled => Ok(IncrementalPrepare::Ready {
                extra_dirty_nodes: BTreeSet::new(),
                paths_to_load: BTreeSet::new(),
            }),
        }
    }

    fn encode_incremental(
        &self,
        input: IncrementalEncodeInput<'_>,
    ) -> Result<IncrementalEncoded, FolderCodecError> {
        if matches!(self.incremental, IncrementalMode::Disabled) {
            return Ok(IncrementalEncoded::Declined);
        }
        if input.dirty_nodes.is_empty() && self.fault.diverges_incremental() {
            return Ok(IncrementalEncoded::Encoded(Encoded {
                patch: FolderPatch::default(),
                state: CodecState::default(),
            }));
        }
        let existing: BTreeSet<String> = input.existing.keys().cloned().collect();
        let format = if self.fault.diverges_incremental() {
            JsonFormat::Compact
        } else {
            JsonFormat::Pretty
        };
        let encoded = self.encode_full(&existing, input.graph, format)?;
        Ok(IncrementalEncoded::Encoded(encoded))
    }

    fn check(
        &self,
        _paths: &[String],
        _files: &[FolderFile],
        delta: &GraphDelta,
        _ontology: Option<&CodecOntology>,
    ) -> Result<CheckAnswer, FolderCodecError> {
        if self.fault.admits_invalid_commit() {
            return Ok(CheckAnswer::Admit);
        }
        for node in &delta.nodes {
            Self::admit_node(node)?;
        }
        Ok(CheckAnswer::Admit)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use relate_core::{PropertyMap, Value};
    use relate_engine_api::RedoOp;
    use relate_executor::Graph;
    use relate_model::folder_codec::{
        CodecErrorKind, CodecState, DecodeInput, EncodeNode, FolderCodec, FolderFile, RefusalPoint,
    };
    use relate_model::{CypherValue, IndexMap};

    use super::{Fault, IncrementalMode, SyntheticJsonCodec, EXTENSION};
    use crate::folder_verify::{
        assert_folder_crash_recovery, assert_folder_round_trip, FolderWorkload, JOURNAL_INTENT,
    };
    use crate::vfs_snapshot::is_engine_path;

    struct SyntheticWorkload {
        refusal_point: RefusalPoint,
        incremental: IncrementalMode,
        fault: Fault,
    }

    impl SyntheticWorkload {
        fn healthy() -> Self {
            Self {
                refusal_point: RefusalPoint::Commit,
                incremental: IncrementalMode::Enabled,
                fault: Fault::None,
            }
        }
    }

    fn find_by_name(graph: &Graph, name: &str) -> i64 {
        let ts = graph.commit_ts();
        graph
            .all_node_ids_at(ts)
            .into_iter()
            .find(|id| {
                graph
                    .node_at(*id, ts)
                    .and_then(|n| n.properties().get("name").cloned())
                    == Some(Value::String(name.into()))
            })
            .unwrap_or_else(|| panic!("missing node with name '{name}'"))
    }

    impl FolderWorkload for SyntheticWorkload {
        fn codec(&self) -> Arc<dyn FolderCodec> {
            Arc::new(SyntheticJsonCodec::configured(
                self.refusal_point,
                self.incremental,
                self.fault.clone(),
            ))
        }

        fn seed_files(&self) -> Vec<(String, Vec<u8>)> {
            let alpha = serde_json::json!({
                "labels": ["Item"],
                "props": { "name": "alpha", "count": 1, "note": "first" },
                "rels": [{ "type": "LINKS", "to": "Item/sub/beta", "props": { "weight": 7, "tag": "seed" } }]
            });
            let beta = serde_json::json!({
                "labels": ["Item"],
                "props": { "name": "sub/beta", "count": 2, "note": "second" },
                "rels": []
            });
            vec![
                (
                    "Item/alpha.node.json".to_string(),
                    serde_json::to_vec_pretty(&alpha).unwrap(),
                ),
                (
                    "Item/sub/beta.node.json".to_string(),
                    serde_json::to_vec_pretty(&beta).unwrap(),
                ),
                ("README.txt".to_string(), b"ignored by codec\n".to_vec()),
            ]
        }

        fn mutation_count(&self) -> usize {
            2
        }

        fn mutation_ops(&self, step: usize, graph: &Graph) -> Vec<RedoOp> {
            match step {
                0 => {
                    let alpha = find_by_name(graph, "alpha");
                    let gamma_id = graph.next_node_id();
                    let rel_id = graph.next_rel_id();
                    vec![
                        RedoOp::SetNodeProp {
                            id: alpha,
                            key: "count".to_string(),
                            value: Value::Int(42),
                        },
                        RedoOp::CreateNode {
                            id: gamma_id,
                            labels: vec!["Item".to_string()].into(),
                            properties: PropertyMap::share(BTreeMap::from([
                                ("name".to_string(), Value::String("sub/gamma".into())),
                                ("count".to_string(), Value::Int(3)),
                                ("note".to_string(), Value::String("created".into())),
                            ])),
                        },
                        RedoOp::CreateRel {
                            id: rel_id,
                            start: alpha,
                            end: gamma_id,
                            rel_type: "LINKS".to_string(),
                            properties: PropertyMap::share(BTreeMap::from([
                                ("weight".to_string(), Value::Int(9)),
                                ("active".to_string(), Value::Bool(true)),
                            ])),
                        },
                    ]
                }
                1 => {
                    let gamma = find_by_name(graph, "sub/gamma");
                    let ts = graph.commit_ts();
                    let rels_to_gamma: Vec<i64> = graph
                        .all_rel_ids_at(ts)
                        .into_iter()
                        .filter(|rid| {
                            graph
                                .rel_at(*rid, ts)
                                .is_some_and(|r| r.start == gamma || r.end == gamma)
                        })
                        .collect();
                    let mut ops: Vec<RedoOp> = rels_to_gamma
                        .into_iter()
                        .map(|id| RedoOp::DeleteRel { id })
                        .collect();
                    ops.push(RedoOp::DeleteNode { id: gamma });
                    let beta = find_by_name(graph, "sub/beta");
                    ops.push(RedoOp::SetNodeProp {
                        id: beta,
                        key: "note".to_string(),
                        value: Value::String("updated".into()),
                    });
                    ops
                }
                other => panic!("unexpected step {other}"),
            }
        }

        fn rejected_mutation(&self, graph: &Graph) -> Option<Vec<RedoOp>> {
            Some(vec![RedoOp::CreateNode {
                id: graph.next_node_id(),
                labels: vec!["Forbidden".to_string()].into(),
                properties: PropertyMap::share(BTreeMap::from([(
                    "name".to_string(),
                    Value::String("bad".into()),
                )])),
            }])
        }
    }

    #[test]
    fn journal_intent_sits_under_engine_dir() {
        assert!(is_engine_path(JOURNAL_INTENT));
    }

    #[test]
    fn file_extensions_matches_extension_token() {
        let codec = SyntheticJsonCodec::new();
        assert_eq!(
            codec.info().file_extensions,
            vec![EXTENSION.trim_start_matches('.')]
        );
    }

    #[test]
    fn node_key_distinguishes_missing_name_from_invalid_segment() {
        let missing = EncodeNode {
            id: 1,
            key: None,
            labels: vec!["Item".to_string()],
            props: IndexMap::new(),
        };
        let err = SyntheticJsonCodec::node_key(&missing).unwrap_err();
        assert!(
            err.to_string()
                .contains("requires a non-empty string 'name'"),
            "got {err}"
        );

        let mut props = IndexMap::new();
        props.insert("name".to_string(), CypherValue::Str("../escape".into()));
        let bad_seg = EncodeNode {
            id: 2,
            key: None,
            labels: vec!["Item".to_string()],
            props,
        };
        let err = SyntheticJsonCodec::node_key(&bad_seg).unwrap_err();
        assert!(
            err.to_string().contains("invalid path segment"),
            "got {err}"
        );
    }

    #[test]
    fn node_key_refuses_unlabelled_or_empty_label_node() {
        for labels in [Vec::new(), vec![String::new()]] {
            let mut props = IndexMap::new();
            props.insert("name".to_string(), CypherValue::Str("alpha".into()));
            let node = EncodeNode {
                id: 3,
                key: None,
                labels,
                props,
            };
            let err = SyntheticJsonCodec::node_key(&node).unwrap_err();
            assert_eq!(err.kind, CodecErrorKind::Unsupported, "got {err}");
        }
    }

    #[test]
    fn decode_fails_closed_on_missing_or_malformed_rels_schema() {
        let codec = SyntheticJsonCodec::new();
        let decode_doc = |doc: serde_json::Value| {
            let file = FolderFile {
                path: "Item/a.node.json".to_string(),
                bytes: serde_json::to_vec(&doc).unwrap(),
            };
            let state = CodecState::default();
            codec.decode(DecodeInput {
                files: &[file],
                ontology: None,
                state: &state,
                value_encoding: 0,
            })
        };

        assert!(decode_doc(serde_json::json!({
            "labels": ["Item"],
            "props": { "name": "a" }
        }))
        .is_err());

        assert!(decode_doc(serde_json::json!({
            "labels": ["Item"],
            "props": { "name": "a" },
            "rels": "not-an-array"
        }))
        .is_err());

        assert!(decode_doc(serde_json::json!({
            "labels": ["Item"],
            "props": { "name": "a" },
            "rels": [{ "type": "LINKS", "to": "Item/b" }]
        }))
        .is_err());

        assert!(decode_doc(serde_json::json!({
            "labels": ["Item"],
            "props": { "name": "a" },
            "rels": [{ "type": "LINKS", "to": "Item/b", "props": 42 }]
        }))
        .is_err());
    }

    #[test]
    fn folder_verify_round_trip_passes_for_healthy_commit_gate_codec() {
        assert_folder_round_trip(&SyntheticWorkload::healthy());
    }

    #[test]
    fn folder_verify_round_trip_passes_for_checkpoint_refusal_codec() {
        assert_folder_round_trip(&SyntheticWorkload {
            refusal_point: RefusalPoint::Checkpoint,
            incremental: IncrementalMode::Disabled,
            fault: Fault::None,
        });
    }

    #[test]
    fn folder_verify_crash_recovery_passes_for_healthy_codec() {
        assert_folder_crash_recovery(&SyntheticWorkload::healthy());
    }

    #[test]
    #[should_panic(expected = "initial checkpoint reload drifted")]
    fn folder_verify_negative_control_catches_dropped_property() {
        assert_folder_round_trip(&SyntheticWorkload {
            fault: Fault::DropProperty { prop: "note" },
            ..SyntheticWorkload::healthy()
        });
    }

    #[test]
    #[should_panic(expected = "initial checkpoint reload drifted")]
    fn folder_verify_negative_control_catches_dropped_node() {
        assert_folder_round_trip(&SyntheticWorkload {
            fault: Fault::DropNode {
                key: "Item/sub/beta",
            },
            ..SyntheticWorkload::healthy()
        });
    }

    #[test]
    #[should_panic(expected = "incremental checkpoint files diverged from full checkpoint files")]
    fn folder_verify_negative_control_catches_incremental_divergence() {
        assert_folder_round_trip(&SyntheticWorkload {
            fault: Fault::DivergeIncremental,
            ..SyntheticWorkload::healthy()
        });
    }

    #[test]
    #[should_panic(expected = "commit gate must refuse rejected_mutation")]
    fn folder_verify_negative_control_catches_unmet_commit_gate_refusal() {
        assert_folder_round_trip(&SyntheticWorkload {
            fault: Fault::AdmitInvalidCommit,
            ..SyntheticWorkload::healthy()
        });
    }

    #[test]
    #[should_panic(expected = "INV-DUR-1 recovered state diverged")]
    fn folder_verify_crash_negative_control_catches_dropped_property() {
        assert_folder_crash_recovery(&SyntheticWorkload {
            fault: Fault::DropProperty { prop: "note" },
            ..SyntheticWorkload::healthy()
        });
    }
}
