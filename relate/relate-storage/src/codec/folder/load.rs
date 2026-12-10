//! The folder store's load half (ADR-0834 §3–§5, ADR-0863): walk the
//! folder, let the codec select and decode its files, and install the
//! keyed graph on the sidecar's stable ids.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use relate_core::{Node, PropertyMap, Relationship, Result};
use relate_engine_api::{GraphImport, SnapshotGraph};
use relate_model::folder_codec::{CodecNode, CodecOntology, CodecRel, FolderFile};

use super::{
    check_identity, codec_failure, folder_context, folder_error, rel_identities, require_open,
    sorted_labels, FolderFiles, FolderKeys, FolderManifest, RelKey, Selection,
};
use crate::codec::committed_ontology::CommittedOntology;
use crate::codec::convert::props_from_cypher;
use crate::codec::model::{seal_loaded, SealTail, INSTALL_SLICE_ROWS, READ_ONLY_SNAPSHOT_REFUSED};
use crate::codec::sidecar::{
    read_manifest, read_walked, vault_stats, write_manifest, FileStat, GuardedFiles, IdAssigner,
    IdKind, NoExtension, SidecarManifest, VaultWalk, WalkedPath,
};
use crate::snapshot::{DeferredOpenAction, LoadedSnapshot};
use crate::StoreTarget;

pub(crate) fn load_with_checkpoint_lsn<G: SnapshotGraph>(
    target: &StoreTarget,
    locator: Option<&str>,
) -> Result<LoadedSnapshot<G>> {
    let open = require_open(target)?;
    let candidates = FolderFiles::new(open.codec(), locator, Selection::Candidates);
    let name = open.codec().name();
    candidates.recover(target)?;
    let sidecar = read_manifest::<NoExtension>(target, &candidates)?;
    check_identity(
        &candidates,
        sidecar.as_ref().map(|manifest| &manifest.codec),
    )?;
    let bootstrap = SidecarManifest::bootstrap(candidates.identity(), NoExtension {});
    let manifest = sidecar.as_ref().unwrap_or(&bootstrap);
    if manifest.read_only {
        return Err(folder_error(name, READ_ONLY_SNAPSHOT_REFUSED));
    }
    let Selected {
        chosen,
        stats,
        committed,
        ontology,
        files,
    } = select_files(target, &candidates)?;
    let class = FolderFiles {
        selection: Selection::Chosen(Arc::clone(&chosen)),
        ..candidates
    };
    let decoded = class
        .codec
        .decode(&files, ontology.as_ref())
        .map_err(|e| codec_failure(name, "decode", e))?;
    drop(files);
    let (_, marker) = manifest.resolve_value_encoding()?;

    let graph = G::default();
    let nodes = install_nodes(&graph, &class, &decoded.nodes, manifest)?;
    let rels = install_rels(&graph, &class, &decoded.rels, &nodes, manifest)?;
    let keys = FolderKeys::new(
        name,
        nodes
            .ids()
            .iter()
            .map(|(key, id)| (*id, key.clone()))
            .collect(),
    );
    seal_loaded(
        &graph,
        SealTail {
            next_node_id: nodes.next_id(),
            next_rel_id: rels.next_id(),
            loaded: !decoded.nodes.is_empty(),
            // The read-only claim refused above.
            read_only: false,
            wire: manifest.catalog.clone(),
            envelope_commit_ts: Some(manifest.commit_ts),
            theater: manifest.theater.clone(),
        },
    )?;

    let deferred = record_expectation(&class, sidecar.as_ref(), stats, nodes, rels);
    let snapshot = LoadedSnapshot {
        graph,
        checkpoint_lsn: manifest.checkpoint_lsn,
        ontology: manifest.ontology.clone(),
        marker,
        deferred,
        committed: committed.map(|ontology| ontology.committed),
        folder_keys: Some(keys),
    };
    open.record_load(locator, chosen);
    Ok(snapshot)
}

/// The load's sidecar re-baseline (ADR-0406 §5): the sidecar the load
/// read (`previous`) — or, with none, the bootstrap one — with this
/// load's codec identity, guarded files and stable ids; deferred to the
/// writable open as its one write when it differs from `previous`.
fn record_expectation(
    class: &FolderFiles<'_>,
    previous: Option<&FolderManifest>,
    files: BTreeMap<String, FileStat>,
    nodes: IdAssigner,
    rels: IdAssigner,
) -> Option<DeferredOpenAction> {
    let base = previous
        .cloned()
        .unwrap_or_else(|| SidecarManifest::bootstrap(class.identity(), NoExtension {}));
    let expectation = SidecarManifest {
        codec: class.identity(),
        next_node_id: nodes.next_id(),
        next_rel_id: rels.next_id(),
        files,
        node_ids: nodes.into_ids(),
        rel_ids: rels.into_ids(),
        ..base
    };
    (previous != Some(&expectation)).then(|| {
        DeferredOpenAction::new(move |target| {
            let class = FolderFiles::of(require_open(target)?)?;
            write_manifest(&*target.vfs(), &class, &expectation)
        })
    })
}

/// What the load's selection read: the codec's selection, the guard
/// stats of every guarded file, the committed ontology (and the codec's
/// view of it), and the selected files' bytes.
struct Selected {
    chosen: Arc<BTreeSet<String>>,
    stats: BTreeMap<String, FileStat>,
    committed: Option<CommittedOntology>,
    ontology: Option<CodecOntology>,
    files: Vec<FolderFile>,
}

/// Walk every candidate path, read the store's own files and resolve the
/// committed ontology from them, offer the rest to the codec's `select`,
/// and read only the files it selects (ADR-0863). `markdown.exclude` is
/// the markdown codec's own (ADR-0804): a folder store walks under no
/// exclusion set.
fn select_files(target: &StoreTarget, candidates: &FolderFiles<'_>) -> Result<Selected> {
    let vfs = target.vfs();
    let walked = VaultWalk::new(&*vfs, candidates).paths()?;
    let (store_paths, offered): (Vec<WalkedPath>, Vec<WalkedPath>) = walked
        .into_iter()
        .partition(|walked| candidates.is_store_file(&walked.path));
    let store = read_walked(&*vfs, &store_paths)?;
    let mut stats = vault_stats(&store);
    let store_files: GuardedFiles = store
        .into_iter()
        .map(|file| (file.walked.path, file.bytes))
        .collect();
    let committed = candidates.committed(target, &store_files)?;
    let ontology = candidates.for_codec(|| Ok(committed.as_ref()))?;
    let offered_paths: Vec<String> = offered.iter().map(|walked| walked.path.clone()).collect();
    let chosen = Arc::new(candidates.select(&offered_paths, ontology.as_ref())?);
    let selected: Vec<WalkedPath> = offered
        .into_iter()
        .filter(|walked| chosen.contains(&walked.path))
        .collect();
    let data = read_walked(&*vfs, &selected)?;
    stats.extend(vault_stats(&data));
    let files = data
        .into_iter()
        .map(|file| FolderFile {
            path: file.walked.path,
            bytes: file.bytes,
        })
        .collect();
    Ok(Selected {
        chosen,
        stats,
        committed,
        ontology,
        files,
    })
}

/// Install the decoded nodes in bounded slices, restoring every key's
/// sidecar id and handing a fresh one to a key the sidecar does not
/// hold. A duplicate key fails the open.
fn install_nodes(
    graph: &impl GraphImport,
    class: &FolderFiles<'_>,
    nodes: &[CodecNode],
    manifest: &FolderManifest,
) -> Result<IdAssigner> {
    let name = class.name();
    let mut ids = IdAssigner::new(IdKind::Node, manifest.next_node_id)?;
    for chunk in nodes.chunks(INSTALL_SLICE_ROWS) {
        let mut rows = Vec::with_capacity(chunk.len());
        for node in chunk {
            if ids.assigned(&node.key).is_some() {
                return Err(folder_error(
                    name,
                    format!("decode: two nodes share the key '{}'", node.key),
                ));
            }
            let id = ids.assign(manifest.node_ids.get(&node.key).copied(), &node.key)?;
            let props = props_from_cypher(&node.props)
                .map_err(|e| folder_context(name, format_args!("node '{}'", node.key), e))?;
            rows.push(Node {
                id,
                labels: Arc::new(sorted_labels(&node.labels)),
                properties: PropertyMap::share(props),
            });
        }
        graph
            .load_checkpoint_nodes(&rows)
            .map_err(|e| folder_context(name, "restoring nodes", e))?;
    }
    Ok(ids)
}

/// One decoded relationship ready to install: its identity inputs, its
/// endpoints' ids and its persisted properties.
struct PreparedRel<'a> {
    key: RelKey<'a>,
    start: i64,
    end: i64,
    properties: Arc<PropertyMap>,
}

impl<'a> AsRef<RelKey<'a>> for PreparedRel<'a> {
    fn as_ref(&self) -> &RelKey<'a> {
        &self.key
    }
}

/// Install the decoded relationships in bounded slices: every endpoint
/// resolves to a decoded node (a dangling one fails the open), every
/// identity restores its sidecar id or takes a fresh one, and each row
/// is built with its final id.
fn install_rels(
    graph: &impl GraphImport,
    class: &FolderFiles<'_>,
    rels: &[CodecRel],
    nodes: &IdAssigner,
    manifest: &FolderManifest,
) -> Result<IdAssigner> {
    let name = class.name();
    let endpoint = |key: &str| {
        nodes.assigned(key).ok_or_else(|| {
            folder_error(
                name,
                format!("decode: a relationship names '{key}', which no decoded node carries"),
            )
        })
    };
    let prepared = rels
        .iter()
        .map(|rel| {
            let properties = PropertyMap::share(props_from_cypher(&rel.props).map_err(|e| {
                folder_context(name, format_args!("relationship '{}'", rel.rel_type), e)
            })?);
            Ok(PreparedRel {
                key: RelKey::new(&rel.start, &rel.rel_type, &rel.end, &properties)?,
                start: endpoint(&rel.start)?,
                end: endpoint(&rel.end)?,
                properties,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    // An identity ranks a relationship among all of them, so it is known
    // only once every row is prepared — one per row, in row order.
    let identities = rel_identities(&prepared);
    let mut ids = IdAssigner::new(IdKind::Relationship, manifest.next_rel_id)?;
    let slices = prepared
        .chunks(INSTALL_SLICE_ROWS)
        .zip(identities.chunks(INSTALL_SLICE_ROWS));
    for (slice, identities) in slices {
        let rows = slice
            .iter()
            .zip(identities)
            .map(|(rel, identity)| {
                Ok(Relationship {
                    id: ids.assign(manifest.rel_ids.get(identity).copied(), identity)?,
                    start: rel.start,
                    end: rel.end,
                    rel_type: rel.key.rel_type().to_string(),
                    properties: Arc::clone(&rel.properties),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        graph
            .load_checkpoint_rels(&rows)
            .map_err(|e| folder_context(name, "restoring relationships", e))?;
    }
    Ok(ids)
}
