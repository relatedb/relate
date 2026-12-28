use std::collections::{BTreeMap, BTreeSet};

use relate_core::{PropertyMap, Value};
use relate_engine_api::{legacy_property_encoding, IndexDetailSpec, IndexKindSpec, RedoOp};
use relate_markdown::{fold_case, is_reserved_view_file_name, sanitize_name_path};
use relate_storage::MarkdownBodyProperties;

const REL_TYPES: [&str; 3] = ["LINKS", "MENTIONS", "RELATES"];

pub const FULL_ONTOLOGY: &str = "\
schema: https://neo4j.com/docs/ontology-graph-spec/1.1.0/schema.json
id: fidelity-vault
version: \"1\"
nodes:
  alpha:
    label: Alpha
    properties:
      name: { type: STRING, key: true }
  beta:
    label: Beta
    properties:
      slug: { type: STRING, key: true }
  gamma:
    label: Gamma
    properties:
      title: { type: STRING, key: true }
relationships:
  links: { type: LINKS, from: { node: alpha }, to: { node: beta } }
  mentions: { type: MENTIONS, from: { node: alpha }, to: { node: gamma } }
  relates: { type: RELATES, from: { node: beta }, to: { node: gamma } }
";

pub const CUSTOM_BODIES_SPEC: &str = "summary,notes;Beta=summary,review";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelKind {
    Alpha,
    Beta,
    Gamma,
}

impl LabelKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Alpha => "Alpha",
            Self::Beta => "Beta",
            Self::Gamma => "Gamma",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodySlot {
    Primary,
    Secondary,
}

#[derive(Clone, Copy)]
struct NodeKeys {
    primary: &'static str,
    extra_beta: Option<&'static str>,
}

impl NodeKeys {
    fn contains(self, prop: &str) -> bool {
        prop == self.primary || self.extra_beta == Some(prop)
    }

    fn iter(self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.primary).chain(self.extra_beta)
    }
}

struct LabelVocab {
    key: &'static str,
    primary_body: String,
    secondary_body: Option<String>,
}

struct KeyVocabulary {
    alpha: LabelVocab,
    beta: LabelVocab,
    gamma: LabelVocab,
}

impl KeyVocabulary {
    fn new(with_ontology: bool, custom_bodies: bool) -> Self {
        let bodies = if custom_bodies {
            MarkdownBodyProperties::parse(CUSTOM_BODIES_SPEC).expect("custom bodies")
        } else {
            MarkdownBodyProperties::parse("body").expect("default body")
        };
        let entry = |label: LabelKind, key: &'static str| {
            let list = bodies
                .per_label
                .get(label.as_str())
                .unwrap_or(&bodies.default);
            LabelVocab {
                key,
                primary_body: list[0].clone(),
                secondary_body: list.get(1).cloned(),
            }
        };
        let (alpha_key, beta_key, gamma_key) = if with_ontology {
            ("name", "slug", "title")
        } else {
            ("name", "name", "name")
        };
        Self {
            alpha: entry(LabelKind::Alpha, alpha_key),
            beta: entry(LabelKind::Beta, beta_key),
            gamma: entry(LabelKind::Gamma, gamma_key),
        }
    }

    fn for_label(&self, label: LabelKind) -> &LabelVocab {
        match label {
            LabelKind::Alpha => &self.alpha,
            LabelKind::Beta => &self.beta,
            LabelKind::Gamma => &self.gamma,
        }
    }

    fn node_keys(&self, label: LabelKind, extra_beta: bool) -> NodeKeys {
        let primary = self.for_label(label).key;
        let beta = self.beta.key;
        NodeKeys {
            primary,
            extra_beta: (extra_beta && beta != primary).then_some(beta),
        }
    }

    fn body_prop(&self, label: LabelKind, slot: BodySlot) -> &str {
        let entry = self.for_label(label);
        match slot {
            BodySlot::Primary => &entry.primary_body,
            BodySlot::Secondary => entry
                .secondary_body
                .as_deref()
                .unwrap_or(&entry.primary_body),
        }
    }

    fn secondary_body(&self, label: LabelKind) -> Option<&str> {
        self.for_label(label).secondary_body.as_deref()
    }

    fn reserves(&self, label: LabelKind, extra_beta: bool, prop: &str) -> bool {
        let entry = self.for_label(label);
        self.node_keys(label, extra_beta).contains(prop)
            || prop == entry.primary_body
            || entry.secondary_body.as_deref() == Some(prop)
            || prop == "embedding"
            || REL_TYPES.contains(&prop)
    }
}

#[derive(Clone, Debug)]
pub struct NodeInit {
    pub label: LabelKind,
    pub extra_beta: bool,
    pub extra_tag: bool,
    pub key: String,
    pub props: BTreeMap<String, Value>,
    pub body_primary: Option<String>,
    pub body_secondary: Option<String>,
    pub embedding: Option<Value>,
}

#[derive(Clone, Debug)]
pub enum StepSpec {
    AddNode(NodeInit),
    SetProp {
        node_slot: usize,
        key: String,
        value: Value,
    },
    RemoveProp {
        node_slot: usize,
        key: String,
    },
    SetBody {
        node_slot: usize,
        slot: BodySlot,
        text: String,
    },
    RekeyNode {
        node_slot: usize,
        new_key: String,
    },
    UpdateEmbedding {
        node_slot: usize,
        value: Value,
    },
    AddRel {
        start_slot: usize,
        end_slot: usize,
        rel_type_idx: usize,
        props: BTreeMap<String, Value>,
    },
    SetRelProp {
        rel_slot: usize,
        key: String,
        value: Value,
    },
    DeleteRel {
        rel_slot: usize,
    },
    DeleteNode {
        node_slot: usize,
    },
}

#[derive(Clone, Debug)]
pub struct MarkdownScenario {
    pub with_ontology: bool,
    pub custom_bodies: bool,
    pub with_vector_index: bool,
    pub initial_nodes: Vec<NodeInit>,
    pub steps: Vec<StepSpec>,
}

#[derive(Clone)]
struct LiveNode {
    id: i64,
    label: LabelKind,
    extra_beta: bool,
    key_value: String,
    folded_path: String,
    mutable_props: BTreeSet<String>,
}

#[derive(Clone)]
struct LiveRel {
    id: i64,
    start: i64,
    end: i64,
    rel_type: String,
    props: BTreeMap<String, Value>,
}

pub struct VaultModel {
    vocab: KeyVocabulary,
    with_vector_index: bool,
    next_node_id: i64,
    next_rel_id: i64,
    nodes: Vec<LiveNode>,
    rels: Vec<LiveRel>,
}

impl VaultModel {
    fn new(scenario: &MarkdownScenario) -> Self {
        Self {
            vocab: KeyVocabulary::new(scenario.with_ontology, scenario.custom_bodies),
            with_vector_index: scenario.with_vector_index,
            next_node_id: 1,
            next_rel_id: 1,
            nodes: Vec::new(),
            rels: Vec::new(),
        }
    }

    fn node_at(&self, slot: usize) -> Option<usize> {
        (!self.nodes.is_empty()).then(|| slot % self.nodes.len())
    }

    fn rel_at(&self, slot: usize) -> Option<usize> {
        (!self.rels.is_empty()).then(|| slot % self.rels.len())
    }

    fn paths_where(
        &self,
        skip_id: Option<i64>,
        mut pred: impl FnMut(&LiveNode) -> bool,
    ) -> BTreeSet<String> {
        self.nodes
            .iter()
            .filter(|n| Some(n.id) != skip_id && pred(n))
            .map(|n| n.folded_path.clone())
            .collect()
    }

    fn has_path_conflict(
        &self,
        label: LabelKind,
        extra_beta: bool,
        folded_path: &str,
        skip_id: Option<i64>,
    ) -> bool {
        self.paths_where(skip_id, |n| n.label == label)
            .contains(folded_path)
            || ((label == LabelKind::Beta || extra_beta)
                && self
                    .paths_where(skip_id, |n| n.label == LabelKind::Beta || n.extra_beta)
                    .contains(folded_path))
    }

    fn rel_signature(
        start: i64,
        end: i64,
        rel_type: &str,
        props: &BTreeMap<String, Value>,
    ) -> String {
        let tagged = Value::map(props.clone()).to_json_tagged();
        format!("{start}|{rel_type}|{end}|{tagged}")
    }

    fn has_rel_signature(
        &self,
        start: i64,
        end: i64,
        rel_type: &str,
        props: &BTreeMap<String, Value>,
        skip_rel_id: Option<i64>,
    ) -> bool {
        let sig = Self::rel_signature(start, end, rel_type, props);
        self.rels.iter().any(|r| {
            Some(r.id) != skip_rel_id
                && Self::rel_signature(r.start, r.end, &r.rel_type, &r.props) == sig
        })
    }

    fn valid_key_fold(raw: &str) -> Option<String> {
        let sanitized = sanitize_name_path(raw).ok()?;
        let stem = sanitized.rsplit('/').next()?;
        if stem.is_empty() || is_reserved_view_file_name(&format!("{stem}.md")) {
            return None;
        }
        Some(fold_case(&sanitized))
    }

    fn build_create_node(&mut self, init: &NodeInit) -> Option<RedoOp> {
        let folded_path = Self::valid_key_fold(&init.key)?;
        let extra_beta = init.extra_beta && init.label == LabelKind::Alpha;
        if self.has_path_conflict(init.label, extra_beta, &folded_path, None) {
            return None;
        }

        let id = self.next_node_id;
        self.next_node_id += 1;

        let mut labels = vec![init.label.as_str().to_string()];
        if extra_beta {
            labels.push(LabelKind::Beta.as_str().to_string());
        }
        if init.extra_tag {
            labels.push("ZetaTag".to_string());
        }

        let mut map = BTreeMap::new();
        let mut mutable_props = BTreeSet::new();
        for (k, v) in &init.props {
            if self.vocab.reserves(init.label, extra_beta, k) {
                continue;
            }
            map.insert(k.clone(), v.clone());
            mutable_props.insert(k.clone());
        }
        for key_prop in self.vocab.node_keys(init.label, extra_beta).iter() {
            map.insert(key_prop.to_string(), Value::String(init.key.clone().into()));
        }
        if let Some(body) = &init.body_primary {
            map.insert(
                self.vocab
                    .body_prop(init.label, BodySlot::Primary)
                    .to_string(),
                Value::String(body.clone().into()),
            );
        }
        if let (Some(sec_name), Some(sec_text)) =
            (self.vocab.secondary_body(init.label), &init.body_secondary)
        {
            map.insert(sec_name.to_string(), Value::String(sec_text.clone().into()));
        }
        if self.with_vector_index && init.label == LabelKind::Alpha {
            if let Some(emb) = &init.embedding {
                map.insert("embedding".to_string(), emb.clone());
            }
        }

        self.nodes.push(LiveNode {
            id,
            label: init.label,
            extra_beta,
            key_value: init.key.clone(),
            folded_path,
            mutable_props,
        });
        Some(RedoOp::CreateNode {
            id,
            labels: labels.into(),
            properties: PropertyMap::share(map),
        })
    }

    pub fn compile_scenario(scenario: &MarkdownScenario) -> Vec<Vec<RedoOp>> {
        let mut model = Self::new(scenario);
        let mut commits: Vec<Vec<RedoOp>> = Vec::new();

        if scenario.with_vector_index {
            commits.push(vec![
                RedoOp::CreateIndex {
                    name: "alpha_emb_vec".to_string(),
                    label: "Alpha".to_string(),
                    property: legacy_property_encoding(
                        "embedding",
                        IndexKindSpec::Vector,
                        "alpha_emb_vec",
                    ),
                },
                RedoOp::CatalogIndexDetail {
                    name: "alpha_emb_vec".to_string(),
                    detail: IndexDetailSpec {
                        kind: IndexKindSpec::Vector,
                        relationship: false,
                        labels: vec!["Alpha".to_string()],
                        properties: vec!["embedding".to_string()],
                        with_properties: Vec::new(),
                    },
                    options: serde_json::json!({}),
                },
            ]);
        }

        let init_ops: Vec<RedoOp> = scenario
            .initial_nodes
            .iter()
            .filter_map(|init| model.build_create_node(init))
            .collect();
        if !init_ops.is_empty() {
            commits.push(init_ops);
        }

        for step in &scenario.steps {
            let ops = model.compile_step(step);
            if !ops.is_empty() {
                commits.push(ops);
            }
        }
        commits
    }

    fn compile_step(&mut self, step: &StepSpec) -> Vec<RedoOp> {
        match step {
            StepSpec::AddNode(init) => self.build_create_node(init).into_iter().collect(),
            StepSpec::SetProp {
                node_slot,
                key,
                value,
            } => {
                let Some(idx) = self.node_at(*node_slot) else {
                    return Vec::new();
                };
                let node = &self.nodes[idx];
                if self.vocab.reserves(node.label, node.extra_beta, key) {
                    return Vec::new();
                }
                let id = node.id;
                self.nodes[idx].mutable_props.insert(key.clone());
                vec![RedoOp::SetNodeProp {
                    id,
                    key: key.clone(),
                    value: value.clone(),
                }]
            }
            StepSpec::RemoveProp { node_slot, key } => {
                let Some(idx) = self.node_at(*node_slot) else {
                    return Vec::new();
                };
                if !self.nodes[idx].mutable_props.remove(key) {
                    return Vec::new();
                }
                vec![RedoOp::RemoveNodeProp {
                    id: self.nodes[idx].id,
                    key: key.clone(),
                }]
            }
            StepSpec::SetBody {
                node_slot,
                slot,
                text,
            } => {
                let Some(idx) = self.node_at(*node_slot) else {
                    return Vec::new();
                };
                let node = &self.nodes[idx];
                let prop = self.vocab.body_prop(node.label, *slot);
                vec![RedoOp::SetNodeProp {
                    id: node.id,
                    key: prop.to_string(),
                    value: Value::String(text.clone().into()),
                }]
            }
            StepSpec::RekeyNode { node_slot, new_key } => {
                let Some(idx) = self.node_at(*node_slot) else {
                    return Vec::new();
                };
                let Some(folded_path) = Self::valid_key_fold(new_key) else {
                    return Vec::new();
                };
                let node = &self.nodes[idx];
                if node.key_value == *new_key
                    || self.has_path_conflict(
                        node.label,
                        node.extra_beta,
                        &folded_path,
                        Some(node.id),
                    )
                {
                    return Vec::new();
                }
                let id = node.id;
                let keys = self.vocab.node_keys(node.label, node.extra_beta);
                self.nodes[idx].key_value = new_key.clone();
                self.nodes[idx].folded_path = folded_path;
                keys.iter()
                    .map(|key_prop| RedoOp::SetNodeProp {
                        id,
                        key: key_prop.to_string(),
                        value: Value::String(new_key.clone().into()),
                    })
                    .collect()
            }
            StepSpec::UpdateEmbedding { node_slot, value } => {
                if !self.with_vector_index {
                    return Vec::new();
                }
                let alphas: Vec<i64> = self
                    .nodes
                    .iter()
                    .filter(|n| n.label == LabelKind::Alpha)
                    .map(|n| n.id)
                    .collect();
                if alphas.is_empty() {
                    return Vec::new();
                }
                vec![RedoOp::SetNodeProp {
                    id: alphas[node_slot % alphas.len()],
                    key: "embedding".to_string(),
                    value: value.clone(),
                }]
            }
            StepSpec::AddRel {
                start_slot,
                end_slot,
                rel_type_idx,
                props,
            } => {
                let (Some(start_idx), Some(end_idx)) =
                    (self.node_at(*start_slot), self.node_at(*end_slot))
                else {
                    return Vec::new();
                };
                let start = self.nodes[start_idx].id;
                let end = self.nodes[end_idx].id;
                let rel_type = REL_TYPES[rel_type_idx % REL_TYPES.len()];
                let clean: BTreeMap<String, Value> = props
                    .iter()
                    .filter(|(k, _)| k.as_str() != "target")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if self.has_rel_signature(start, end, rel_type, &clean, None) {
                    return Vec::new();
                }
                let id = self.next_rel_id;
                self.next_rel_id += 1;
                self.rels.push(LiveRel {
                    id,
                    start,
                    end,
                    rel_type: rel_type.to_string(),
                    props: clean.clone(),
                });
                vec![RedoOp::CreateRel {
                    id,
                    start,
                    end,
                    rel_type: rel_type.to_string(),
                    properties: PropertyMap::share(clean),
                }]
            }
            StepSpec::SetRelProp {
                rel_slot,
                key,
                value,
            } => {
                if key == "target" {
                    return Vec::new();
                }
                let Some(idx) = self.rel_at(*rel_slot) else {
                    return Vec::new();
                };
                let mut next_props = self.rels[idx].props.clone();
                next_props.insert(key.clone(), value.clone());
                if self.has_rel_signature(
                    self.rels[idx].start,
                    self.rels[idx].end,
                    &self.rels[idx].rel_type,
                    &next_props,
                    Some(self.rels[idx].id),
                ) {
                    return Vec::new();
                }
                self.rels[idx].props = next_props;
                vec![RedoOp::SetRelProp {
                    id: self.rels[idx].id,
                    key: key.clone(),
                    value: value.clone(),
                }]
            }
            StepSpec::DeleteRel { rel_slot } => {
                let Some(idx) = self.rel_at(*rel_slot) else {
                    return Vec::new();
                };
                let removed = self.rels.remove(idx);
                vec![RedoOp::DeleteRel { id: removed.id }]
            }
            StepSpec::DeleteNode { node_slot } => {
                if self.nodes.len() <= 1 {
                    return Vec::new();
                }
                let Some(idx) = self.node_at(*node_slot) else {
                    return Vec::new();
                };
                let removed = self.nodes.remove(idx);
                let mut ops = Vec::new();
                let mut kept = Vec::new();
                for rel in self.rels.drain(..) {
                    if rel.start == removed.id || rel.end == removed.id {
                        ops.push(RedoOp::DeleteRel { id: rel.id });
                    } else {
                        kept.push(rel);
                    }
                }
                self.rels = kept;
                ops.push(RedoOp::DeleteNode { id: removed.id });
                ops
            }
        }
    }
}
