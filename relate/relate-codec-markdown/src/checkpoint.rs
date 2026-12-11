//! The encode pipeline (ADR-0406 §5, ADR-0877): render the graph back
//! into the vault's files — the learned-schema regeneration, the
//! node-file plan, the link plan, the render and the views, each one
//! named pass below in pipeline order; [`encode`] is the wiring. The
//! host guards, journals and applies the patch it answers with.
//!
//! Extracted from `mod.rs` (the no-1k-line rule, LABS-311); the
//! label-key rule (ADR-0806) lives in [`super::label_keys`] — this
//! file's plan loop drives its write-side wrapper.

use std::collections::{BTreeMap, BTreeSet};

use relate_core::{Error, Result};
use relate_markdown as md;
use relate_model::folder_codec::{
    EncodeInput, EncodeNode, EncodeRel, FolderFile, FolderPatch, NodeKey,
};
use relate_model::{CypherValue, IndexMap};
use serde_json::Value as Json;

use super::label_keys::{extract_key_value, sanitize_key_name, Carrier, LabelKeyPlan};
use super::record::{LearnedSchema, MarkdownRecord};
use super::vault::path_is_view;
use super::views;
use super::{
    infer_key_for_checkpoint, refusal_text, vault_key, MarkdownBodyProperties, NodePlan, Placement,
    VAULT_LABEL,
};

/// The checkpoint's wall clock, read once by the orchestrator — the
/// derived views stay pure over plan + changes (the changelog's date
/// heading is this time; the graph's commit counter is not a clock). A
/// clock before the epoch is reported, never silently dated as
/// 1970-01-01.
fn checkpoint_millis() -> Result<u64> {
    web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .map_err(|e| Error::storage(format!("the system clock is before the epoch: {e}")))
}

/// The node's primary label: the alphabetically first label — the one
/// spelling consulted by the learned-key retention, the key inference,
/// and the plan loop (never insertion order, which a rewrite can
/// change between the three). `None` for a label-less node: the
/// pre-passes skip it; the plan loop is the one that fails it closed
/// with the authored error.
fn primary_label(node: &EncodeNode) -> Option<&str> {
    node.labels.iter().min().map(String::as_str)
}

/// An exchanged property map in the vault's JSON spelling — the
/// render, link and inference passes' one conversion, straight from the
/// exchange's persisted form (ADR-0834 §4) with no detour through
/// engine values; `what` names the carrier in the refusal.
fn json_props(
    props: &IndexMap<String, CypherValue>,
    what: impl std::fmt::Display,
) -> Result<serde_json::Map<String, Json>> {
    relate_model::serde_value::props_to_json(props)
        .map_err(|e| md::vault_unsupported(format!("{what}: invalid graph property {e}")))
}

/// The learned schema, regenerated from the census (ADR-0406 §2): known
/// keys stay (dropped for labels the graph no longer holds), the
/// rel-type vocabulary is the union of what was learned and what the
/// graph now holds, and labels the schema does not know (bootstrap,
/// drift) get the same deterministic key inference load uses — `name`,
/// then `title`, then the alphabetically first string property every
/// node of the label carries.
fn regenerate_learned(
    previous: &LearnedSchema,
    nodes: &[EncodeNode],
    rels: &[EncodeRel],
) -> Result<LearnedSchema> {
    let mut learned = previous.clone();
    for rel in rels {
        learned.rel_types.insert(rel.rel_type.clone());
    }
    // One census: the by-label map of the live labeled nodes is both
    // the retention verdict and the inference's input — the converted
    // property maps are built only for labels the schema does not know,
    // never for the whole graph on the checkpoint hot path.
    let mut by_label: BTreeMap<&str, Vec<&EncodeNode>> = BTreeMap::new();
    for node in nodes {
        if let Some(primary) = primary_label(node) {
            by_label.entry(primary).or_default().push(node);
        }
    }
    learned
        .keys
        .retain(|label, _| by_label.contains_key(label.as_str()));
    for (label, nodes) in &by_label {
        if learned.keys.contains_key(*label) {
            continue;
        }
        // The exchanged property map, converted to the vault's Json
        // shape once for the inference (the render pass's conversion).
        let entries: Vec<BTreeMap<String, Json>> = nodes
            .iter()
            .map(|node| {
                Ok(json_props(&node.props, format_args!("node {}", node.id))?
                    .into_iter()
                    .collect())
            })
            .collect::<Result<Vec<_>>>()?;
        let entries: Vec<&BTreeMap<String, Json>> = entries.iter().collect();
        learned
            .keys
            .insert(label.to_string(), infer_key_for_checkpoint(&entries));
    }
    Ok(learned)
}

/// The plan phase's two path views, one carrier naming the policy each
/// carries — both under the vault's one identity fold, never
/// same-typed positionals a caller could swap: the walked vault's
/// existing paths (the root-file existence refusal's membership view)
/// and the in-progress plan's decided paths (the collision view).
struct PlanPaths<'a> {
    existing_folded: &'a BTreeSet<String>,
    planned_folded: &'a BTreeSet<String>,
}

/// Plan every node's file: the learned key property → filename, the
/// reserved-view refusal, the :Vault root round-trip, and the collision
/// check. Returns the per-node plans. A short fold over
/// [`plan_node`]'s decisions — the load side's phase extraction
/// (parse → canonicalize) mirrored on the write side — node order
/// preserved; the host's exclusion gate judges the planned paths
/// (ADR-0804, ADR-0877). The plan reads only
/// path-set membership, never the walked bytes; the planned-path set
/// is this loop's own state — `plan_node` decides against it
/// read-only, and the fold records each plan beside its `plans` entry.
fn plan_node_files(
    nodes: &[EncodeNode],
    learned: &LearnedSchema,
    existing_folded: &BTreeSet<String>,
) -> Result<BTreeMap<i64, NodePlan>> {
    let mut plans: BTreeMap<i64, NodePlan> = BTreeMap::new();
    // The planned paths, case-folded with the load side's own fold
    // (ADR-0406 §2): load drops a case-only duplicate at canonicalization,
    // so the write side must refuse the same collision the read side
    // would silently resolve — an exact-string set would let `Ada` and
    // `ada` of one label both render (and overwrite each other on
    // case-insensitive filesystems).
    let mut planned_folded: BTreeSet<String> = BTreeSet::new();
    let mut label_keys = LabelKeyPlan::of(learned);
    for node in nodes {
        let paths = PlanPaths {
            existing_folded,
            planned_folded: &planned_folded,
        };
        let plan = plan_node(node, &mut label_keys, &paths)?;
        planned_folded.insert(md::fold_case(&plan.path));
        plans.insert(node.id, plan);
    }
    Ok(plans)
}

/// One node's key choice: the primary label, the learned key property's
/// name and string value, and the sanitized vault name derived from it.
struct KeyChoice<'a> {
    primary: &'a str,
    key_name: String,
    key_value: &'a str,
    name: String,
}

/// The node's key-choice pass: primary-label resolution, the key
/// property lookup (the plan's one fold-resolved view through
/// [`LabelKeyPlan::key_for`] — missing vs non-string, through the one
/// extraction [`super::label_keys::extract_key_value`] the extra-label
/// enforcement shares), and the name sanitization — the three
/// refusals that fire on the choice of key property. The primary key
/// sanitizes to *derive* its name (the planned filename) through the
/// one shared sanitize step ([`super::label_keys::sanitize_key_name`]);
/// an extra-label carrier sanitizes inside the label-key mirror check
/// while comparing against the planned name — the one distinction
/// between the two crossings of the same step.
fn key_choice<'a>(node: &'a EncodeNode, label_keys: &LabelKeyPlan) -> Result<KeyChoice<'a>> {
    let primary = primary_label(node).ok_or_else(|| {
        md::vault_unsupported(format!(
            "node {} has no label; the markdown vault requires at least one label per node",
            node.id
        ))
    })?;
    // The by-label inference pass keyed every labeled node, so every
    // primary resolves in the plan's fold view and the missing-key
    // case is the authored error below, never a silent default.
    let key_name = label_keys
        .key_for(primary)
        .expect("the by-label inference pass keyed every labeled node")
        .to_string();
    let key_value = extract_key_value(node, primary, &key_name)?;
    let name = sanitize_key_name(Carrier::Node(node.id), primary, key_value)?;
    Ok(KeyChoice {
        primary,
        key_name,
        key_value,
        name,
    })
}

/// One node's plan decision — the plan loop's per-node body as one
/// named pass, the policy gates in their fixed order: the
/// primary-label resolution, the key-property extraction and type
/// gate, the name/label sanitization, the placement decision (the
/// :Vault root round-trip or a sanitized label directory, each arm
/// validating its own precondition), the reserved-view refusal, the
/// fold-collision refusal, and the label-key registration and
/// validation ([`LabelKeyPlan::enforce`], ADR-0806). Returns the node's [`NodePlan`]; read-only over the
/// plan's two path views ([`PlanPaths`]) — the fold that calls this
/// records each plan beside the set.
fn plan_node(
    node: &EncodeNode,
    label_keys: &mut LabelKeyPlan,
    paths: &PlanPaths<'_>,
) -> Result<NodePlan> {
    let KeyChoice {
        primary,
        key_name,
        key_value,
        name,
    } = key_choice(node, label_keys)?;
    // The placement decision, made once (ADR-0406 §2): the engine never
    // writes to the vault root — a :Vault node round-trips only into
    // the exact root path it loaded from, decided by provenance (the
    // walked root file), never the ambient directory shape. The root
    // round-trip asks the codec's one root-label home — the same fold
    // the load's collision refusal asks — so a user-created
    // `:vault`/`:VAULT` node round-trips through the root like any
    // `:Vault` node, never into a `vault/` directory the next open
    // would refuse. Every other label takes a sanitized directory of
    // its own — a backticked label can carry characters that are
    // illegal in a path segment (`/`, `:`, …); plain identifier labels
    // sanitize to themselves — and speaks the load's identity: the
    // canonical spelling the vault key, the sidecar's id/rel maps and
    // the embedding keys all agree with what the next open derives.
    // Each arm validates its own precondition: the root arm refuses a
    // node whose root file is gone, the label arm refuses a label
    // whose *sanitized* directory folds to the reserved root spelling —
    // its files would render into a `Vault/` directory the next open
    // refuses (the load's root-label collision), a
    // checkpoint-to-unopenable loop.
    let root_roundtrip = super::is_root_label(primary);
    let (placement, path) = if root_roundtrip {
        let path = format!("{name}.md");
        if !paths.existing_folded.contains(&md::fold_case(&path)) {
            return Err(md::vault_unsupported(format!(
                "node {} has the reserved root label :{VAULT_LABEL} but no existing root file; \
                 the engine never writes to the vault root — give it a real label directory",
                node.id
            )));
        }
        (Placement::Root, path)
    } else {
        let dir = md::sanitize_label(primary).map_err(|e| {
            md::vault_unsupported(format!("node {}: {}", node.id, refusal_text(&e)))
        })?;
        if super::is_root_label(&dir) {
            return Err(md::vault_unsupported(format!(
                "node {} of label {primary} sanitizes to the reserved root directory \
                 '{VAULT_LABEL}'; rename the label",
                node.id
            )));
        }
        let path = format!("{dir}/{name}.md");
        (Placement::Label { dir }, path)
    };
    // A node whose file would land on a reserved view name is
    // refused here — judged on the planned path's final segment,
    // through the same case fold the walk applies, so a nested key
    // like `sub/index` (→ `Person/sub/index.md`) and a case variant
    // like a `Index` key are caught exactly like a top-level one: the
    // regenerated view would overwrite them at the same path and the
    // node would silently disappear at the next open (ADR-0406 §4 —
    // the walk skips the reserved names at every level).
    if path_is_view(&path) {
        return Err(md::vault_unsupported(format!(
            "node {} of label {primary} would render to the reserved view file \
             '{path}'; rename its '{key_name}' value",
            node.id
        )));
    }
    // The path is a one-to-one encoding of the vault key, so the
    // folded planned-path set is the single sufficient collision
    // check (O(log n), not a scan of every planned key) — for root
    // files and label files alike, exact and case-only collisions
    // both included.
    if paths.planned_folded.contains(&md::fold_case(&path)) {
        return Err(md::vault_unsupported(format!(
            "two nodes of label {primary} share the key value '{key_value}'; the vault \
             filename would collide"
        )));
    }
    let vault_key = vault_key(placement.link_label(), &name);
    let mut labels = node.labels.clone();
    labels.sort();
    // `split_first` slices the primary off its extras once — the same
    // slice feeds the label-key enforcement and the plan's own
    // `extra_labels`: the sort puts the primary (the
    // alphabetically-first label `key_choice` chose) first, and
    // `key_choice` refused label-less nodes, so the slice is never
    // empty; the assert pins the primary at the one site that knows
    // the sort order.
    let (sorted, extra_labels) = labels
        .split_first()
        .expect("key_choice refused label-less nodes");
    debug_assert_eq!(sorted.as_str(), primary);
    label_keys.enforce(node, primary, &name, extra_labels)?;
    let plan = NodePlan {
        primary: primary.to_string(),
        placement,
        name,
        vault_key,
        extra_labels: extra_labels.to_vec(),
        path,
    };
    Ok(plan)
}

/// Outgoing link lists by source node id, then relationship type.
type LinksByStart = BTreeMap<i64, BTreeMap<String, Vec<md::LinkEntry>>>;

/// The relationship plan, built in one pass over the relationships: each
/// source node's outgoing link lists, sorted. A link list is a set
/// (ADR-0406 §2), so two relationships of one source, type, target and
/// properties would write one link: refused, never merged (ADR-0877).
fn build_links(
    relationships: &[EncodeRel],
    plans: &BTreeMap<i64, NodePlan>,
) -> Result<LinksByStart> {
    let mut links_by_start: LinksByStart = BTreeMap::new();
    for rel in relationships {
        let end = plans
            .get(&rel.end)
            .expect("the plan loop keyed every node before its relationships");
        // An empty property map converts to the empty map (the codec's
        // converter iterates nothing) — no special case on either side
        // of the codec.
        let entry = md::LinkEntry {
            target: md::LinkTarget::Full {
                label: end.placement.link_label().to_string(),
                key: end.name.clone(),
            },
            properties: json_props(&rel.props, format_args!("relationship {}", rel.id))?
                .into_iter()
                .collect(),
        };
        links_by_start
            .entry(rel.start)
            .or_default()
            .entry(rel.rel_type.clone())
            .or_default()
            .push(entry);
    }
    for (start, by_type) in links_by_start.iter_mut() {
        for (rel_type, entries) in by_type.iter_mut() {
            let count = entries.len();
            *entries = md::LinkEntry::sorted_dedup(std::mem::take(entries));
            if entries.len() != count {
                let source = &plans
                    .get(start)
                    .expect("the plan loop keyed every node before its relationships")
                    .vault_key;
                return Err(md::vault_unsupported(format!(
                    "{source} has two {rel_type} relationships to one target with the same \
                     properties; a link list holds each link once — give them different \
                     properties or delete one"
                )));
            }
        }
    }
    Ok(links_by_start)
}

/// What rendering a label's node files produced: the planned files'
/// bytes and the vector-indexed properties keyed for the sidecar's
/// embeddings map.
type RenderedNodes = (BTreeMap<String, Vec<u8>>, BTreeMap<String, Json>);

/// Render every node file into the planned map, lifting the
/// vector-indexed properties into the sidecar's embeddings map — the
/// render pass reads the plan; it never re-derives labels, keys, or
/// paths.
fn render_node_files(
    nodes: &[EncodeNode],
    plans: &BTreeMap<i64, NodePlan>,
    mut links_by_start: LinksByStart,
    vector_props: &BTreeSet<(String, String)>,
    rel_types: &BTreeSet<String>,
    bodies: &MarkdownBodyProperties,
) -> Result<RenderedNodes> {
    let mut planned: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut embeddings: BTreeMap<String, Json> = BTreeMap::new();
    for node in nodes {
        let plan = plans
            .get(&node.id)
            .expect("the plan loop planned every node");
        let mut properties = json_props(&node.props, format_args!("node {}", node.id))?;
        // The label's vector properties in the set's ascending order —
        // the BTreeSet's ordering is the documented determinism (no
        // second sort).
        for property in vector_props
            .iter()
            .filter(|(label, _)| label.as_str() == plan.primary)
            .map(|(_, property)| property)
        {
            if let Some(value) = properties.remove(property) {
                if !value.is_null() {
                    embeddings.insert(format!("{}#{property}", plan.vault_key), value);
                }
            }
        }
        let doc = md::NodeDoc {
            primary_label: plan.primary.clone(),
            extra_labels: plan.extra_labels.clone(),
            properties: properties.into_iter().collect(),
            links: links_by_start.remove(&node.id).unwrap_or_default(),
        };
        // The label's resolved body-property list (ADR-0460) — the
        // same resolution the load side consulted, from the same
        // configuration the open resolved.
        let rendered = md::render_node_doc(&doc, rel_types, bodies.resolve(&plan.primary))
            .map_err(|e| md::vault_unsupported(format!("{}: {}", plan.path, refusal_text(&e))))?;
        planned.insert(plan.path.clone(), rendered.into_bytes());
    }
    Ok((planned, embeddings))
}

/// Encode the graph into the vault's files (ADR-0406 §5, ADR-0877): the
/// learned schema regenerated, every node planned and rendered with its
/// outgoing links, the vector-indexed properties lifted into the
/// record's embeddings, the views regenerated over the plan and the
/// changes since the files the host read. The patch writes every node
/// file whose bytes change and every view, deletes every node file no
/// node renders to, and keys every node whose vault key changed; the
/// record carries the learned schema, the body configuration in the form
/// the sidecar records and the embeddings.
pub(super) fn encode(
    input: &EncodeInput<'_>,
    record: MarkdownRecord,
    explicit_bodies: Option<&MarkdownBodyProperties>,
) -> Result<(FolderPatch, MarkdownRecord)> {
    let (nodes, rels) = (&input.graph.nodes, &input.graph.rels);
    let existing: BTreeMap<&str, &[u8]> = input
        .files
        .iter()
        .map(|file| (file.path.as_str(), file.bytes.as_slice()))
        .collect();
    let existing_folded: BTreeSet<String> =
        existing.keys().map(|path| md::fold_case(path)).collect();
    let learned = regenerate_learned(&record.learned, nodes, rels)?;
    let bodies = super::resolve_bodies(explicit_bodies, &record.bodies)?;
    let recorded = super::recorded_bodies(explicit_bodies, &record.bodies);

    let plans = plan_node_files(nodes, &learned, &existing_folded)?;
    let links_by_start = build_links(rels, &plans)?;
    let (mut planned, embeddings) = render_node_files(
        nodes,
        &plans,
        links_by_start,
        input.vector_properties,
        &learned.rel_types,
        &bodies,
    )?;
    let changes = changes_since(&existing, &planned);
    let views = views::render(&plans, &changes, checkpoint_millis()?);

    // The one diff feeds the patch too: an added or changed node file
    // is written, a removed one deleted, an unchanged one left alone.
    let mut writes: Vec<FolderFile> = Vec::new();
    let mut deletes: Vec<String> = Vec::new();
    for change in changes {
        match change {
            views::Change::Added(path) | views::Change::Changed(path) => {
                let bytes = planned
                    .remove(&path)
                    .expect("an added or changed file is a planned one");
                writes.push(FolderFile { path, bytes });
            }
            views::Change::Removed(path) => deletes.push(path),
        }
    }
    writes.extend(views.into_iter().map(|(path, text)| FolderFile {
        path,
        bytes: text.into_bytes(),
    }));
    let keys = nodes
        .iter()
        .filter_map(|node| {
            let key = &plans
                .get(&node.id)
                .expect("the plan loop planned every node")
                .vault_key;
            (node.key.as_deref() != Some(key.as_str())).then(|| NodeKey {
                id: node.id,
                key: key.clone(),
            })
        })
        .collect();
    let record = MarkdownRecord {
        learned,
        bodies: recorded,
        embeddings,
    };
    Ok((
        FolderPatch {
            writes,
            deletes,
            keys,
        },
        record,
    ))
}

/// The changelog input: which node files are new, gone, or changed
/// relative to the files as the host read them.
fn changes_since(
    existing: &BTreeMap<&str, &[u8]>,
    planned: &BTreeMap<String, Vec<u8>>,
) -> Vec<views::Change> {
    let mut changes: Vec<views::Change> = Vec::new();
    for (path, bytes) in planned {
        match existing.get(path.as_str()) {
            None => changes.push(views::Change::Added(path.clone())),
            Some(current) if *current != bytes.as_slice() => {
                changes.push(views::Change::Changed(path.clone()))
            }
            Some(_) => {}
        }
    }
    for path in existing.keys() {
        if !planned.contains_key(*path) {
            changes.push(views::Change::Removed(path.to_string()));
        }
    }
    changes
}
