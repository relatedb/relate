//! The folder store's encode half (ADR-0834 §7, ADR-0837 §1): one plan —
//! the codec's patch over the guarded files, checked and keyed — shared
//! by the checkpoint, which applies it under the journal, and the commit
//! gate, which only proves it can be made.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::MutexGuard;

use relate_core::{CancelToken, Node, Relationship, Result};
use relate_engine_api::GraphExport;
use relate_model::folder_codec::{
    CodecOntology, EncodeGraph, EncodeNode, EncodeRel, FolderFile, FolderPatch, NodeKey,
};

use super::{
    check_identity, codec_failure, folder_error, folder_manifest, rel_identities, require_open,
    sorted_labels, Envelope, FolderFiles, FolderManifest, FolderOpen, RelKey, StableIds,
};
use crate::codec::catalog;
use crate::codec::convert::props_to_exchange;
use crate::codec::model::SnapshotContents;
use crate::codec::paths::{check_patch_path, fold_path};
use crate::codec::sidecar::{
    apply_journaled, guarded_census, ApplyFiles, FileStat, GuardedFiles, IdAssigner, IdKind,
};
use crate::StoreTarget;

/// What one encode decides: the folder's files once the patch lands, the
/// files as they are, and every live node's key once the patch lands.
struct Plan {
    planned: GuardedFiles,
    existing: GuardedFiles,
    keys: BTreeMap<i64, String>,
}

/// Encode the graph of `nodes` and `rels` over the guarded files — the
/// codec sees only its own files, never the store's, and the committed
/// ontology parsed from the census when it asks for it — and check the
/// patch: every patch path one of the codec's selected files, every key
/// naming a live node, every node keyed once.
fn plan(
    target: &StoreTarget,
    class: &FolderFiles<'_>,
    previous: Option<&FolderManifest>,
    existing: GuardedFiles,
    nodes: &[Node],
    rels: &[Relationship],
) -> Result<Plan> {
    let name = class.name();
    let recorded: BTreeMap<i64, String> = previous
        .iter()
        .flat_map(|manifest| &manifest.node_ids)
        .map(|(key, id)| (*id, key.clone()))
        .collect();
    let graph = encode_graph(nodes, rels, &recorded)?;
    let (mut existing, files) = class.split(existing);
    let ontology = class.for_codec(|| class.committed(target, &existing))?;
    let FolderPatch {
        writes,
        deletes,
        keys,
    } = class
        .codec
        .encode(&files, &graph, ontology.as_ref())
        .map_err(|e| codec_failure(name, "encode", e))?;
    existing.extend(files.into_iter().map(|file| (file.path, file.bytes)));
    let planned = plan_files(target, class, &existing, writes, deletes, ontology.as_ref())?;
    let keys = check_keys(class, nodes, recorded, keys)?;
    Ok(Plan {
        planned,
        existing,
        keys,
    })
}

/// One encode's census, holding the folder's I/O for its whole life —
/// the checkpoint's journaled apply and the commit gate's plan never
/// interleave with another census — over the store's guarded class.
struct Census<'a> {
    open: &'a FolderOpen,
    class: FolderFiles<'a>,
    previous: Option<FolderManifest>,
    existing: GuardedFiles,
    /// Declared last: released after everything the census read.
    _io: MutexGuard<'a, ()>,
}

impl<'a> Census<'a> {
    /// The census under the folder's I/O, waited for under `cancel`
    /// when the caller carries one ([`FolderOpen::hold_io`]).
    fn take(target: &'a StoreTarget, cancel: Option<&CancelToken>) -> Result<Self> {
        let open = require_open(target)?;
        let io = open.hold_io(cancel)?;
        let class = FolderFiles::of(open)?;
        let (previous, existing) = census(target, &class)?;
        Ok(Self {
            open,
            class,
            previous,
            existing,
            _io: io,
        })
    }
}

/// The guarded census under no exclusion set — `markdown.exclude` is the
/// markdown codec's own (ADR-0804) — after the journal's recovery over
/// the selection and every path the journal names, with the sidecar's
/// codec identity checked: the one prelude of the checkpoint and the
/// commit gate, run by [`Census::take`] under the folder's I/O.
fn census(
    target: &StoreTarget,
    class: &FolderFiles<'_>,
) -> Result<(Option<FolderManifest>, GuardedFiles)> {
    class.recover(target)?;
    let (previous, existing) = guarded_census(target, class)?;
    check_identity(class, previous.as_ref().map(|manifest| &manifest.codec))?;
    Ok((previous, existing))
}

pub(crate) fn checkpoint_at(
    target: &StoreTarget,
    cut: &crate::codec::cut::CheckpointCut<'_>,
) -> Result<crate::version::PublishedMarker> {
    let Census {
        open,
        class,
        previous,
        existing,
        _io,
    } = Census::take(target, None)?;
    let snapshot_ts = cut.snapshot_ts();
    let contents = SnapshotContents::from_graph(cut, snapshot_ts)?;
    let theater = cut.checkpoint_theater_for_write()?;
    let Plan {
        planned,
        existing,
        keys,
    } = plan(
        target,
        &class,
        previous.as_ref(),
        existing,
        &contents.nodes,
        &contents.relationships,
    )?;
    let ids = stable_ids(&contents, &keys)?;

    let ontology = cut.ontology_document();
    let value_encoding = contents.write_version(ontology.is_some());
    let envelope = Envelope {
        checkpoint_lsn: cut.lsn(),
        commit_ts: snapshot_ts,
        value_encoding: Some(value_encoding),
        catalog: catalog::to_json(&contents, &theater),
        theater: Some(theater),
        ontology: ontology.map(str::to_owned),
    };
    let stats = planned
        .iter()
        .map(|(path, bytes)| (path.clone(), FileStat::of(bytes)))
        .collect();
    let manifest = folder_manifest(&class, envelope, stats, ids);
    let files = ApplyFiles {
        existing: &existing,
        planned: &planned,
    };
    apply_journaled(target, &class, cut, files, manifest, |_| Ok(()))?;
    open.reselect(
        planned
            .into_keys()
            .filter(|path| !class.is_store_file(path))
            .collect(),
    );
    Ok(crate::version::PublishedMarker::ValueEncoding(
        value_encoding,
    ))
}

/// The commit gate's check (ADR-0837 §1): encode the graph a commit would
/// leave — `nodes` and `rels`, the store's whole post-commit state — over
/// the folder's files as they are, and plan the patch exactly as the
/// checkpoint would, writing nothing. A codec refusal is the codec's
/// [`Error::CodecRefused`](relate_core::Error::CodecRefused); the folder
/// changed on disk, or a patch the host cannot apply, refuses as at
/// checkpoint. The caller serializes the store's commits from this check
/// through the WAL append. The wait for the folder's I/O — a checkpoint's
/// apply may hold it — stops on `cancel`, the commit's token, with
/// [`Error::Cancelled`](relate_core::Error::Cancelled).
pub fn validate_commit(
    target: &StoreTarget,
    nodes: &[Node],
    rels: &[Relationship],
    cancel: &CancelToken,
) -> Result<()> {
    let census = Census::take(target, Some(cancel))?;
    plan(
        target,
        &census.class,
        census.previous.as_ref(),
        census.existing,
        nodes,
        rels,
    )
    .map(drop)
}

/// Every live node's key once the patch lands: the recorded keys of the
/// live nodes, overridden by the patch's keys — a key naming no live
/// node, or two keys for one node, refuses — and every live node keyed,
/// no two sharing a key.
fn check_keys(
    class: &FolderFiles<'_>,
    nodes: &[Node],
    mut keys: BTreeMap<i64, String>,
    patch_keys: Vec<NodeKey>,
) -> Result<BTreeMap<i64, String>> {
    let name = class.name();
    let live: BTreeSet<i64> = nodes.iter().map(|node| node.id).collect();
    keys.retain(|id, _| live.contains(id));
    let mut rekeyed = BTreeSet::new();
    for NodeKey { id, key } in patch_keys {
        if !live.contains(&id) {
            return Err(folder_error(
                name,
                format!("encode: a key names node {id}, which the graph does not hold"),
            ));
        }
        if !rekeyed.insert(id) {
            return Err(folder_error(
                name,
                format!("encode: the patch keys node {id} twice"),
            ));
        }
        keys.insert(id, key);
    }
    let mut taken = BTreeSet::new();
    for node in nodes {
        let key = keys.get(&node.id).ok_or_else(|| {
            folder_error(
                name,
                format!("encode: node {} was left without a key", node.id),
            )
        })?;
        if !taken.insert(key.as_str()) {
            return Err(folder_error(
                name,
                format!("encode: two nodes share the key '{key}'"),
            ));
        }
    }
    Ok(keys)
}

/// The stable ids the checkpoint's sidecar records over `keys` — the
/// cut's live nodes, each keyed ([`check_keys`]): every node's key and
/// every relationship's identity over its endpoints' keys, each on the
/// cut's own id, the allocator heads the cut's next free ids.
fn stable_ids(contents: &SnapshotContents, keys: &BTreeMap<i64, String>) -> Result<StableIds> {
    let key_of = |id: i64| {
        keys.get(&id)
            .map(String::as_str)
            .expect("check_keys keyed every live node, and an endpoint is one")
    };
    let mut nodes = IdAssigner::new(IdKind::Node, contents.next_node_id)?;
    for (id, key) in keys {
        nodes.assign(Some(*id), key)?;
    }
    let rel_keys = contents
        .relationships
        .iter()
        .map(|rel| {
            RelKey::new(
                key_of(rel.start),
                &rel.rel_type,
                key_of(rel.end),
                &rel.properties,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let mut rels = IdAssigner::new(IdKind::Relationship, contents.next_rel_id)?;
    for (identity, rel) in rel_identities(&rel_keys)
        .iter()
        .zip(&contents.relationships)
    {
        rels.assign(Some(rel.id), identity)?;
    }
    Ok(StableIds { nodes, rels })
}

/// The graph the codec encodes: every node with its id and the key the
/// sidecar holds for it, every relationship between node ids — each
/// property map in the exchange's persisted form, so a value no codec
/// can receive fails here, before the codec is called.
fn encode_graph(
    nodes: &[Node],
    rels: &[Relationship],
    keys: &BTreeMap<i64, String>,
) -> Result<EncodeGraph> {
    let nodes = nodes
        .iter()
        .map(|node| {
            Ok(EncodeNode {
                id: node.id,
                key: keys.get(&node.id).cloned(),
                labels: sorted_labels(&node.labels),
                props: props_to_exchange(&node.properties)
                    .map_err(|e| crate::storage_context(e, format_args!("node {}", node.id)))?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let rels = rels
        .iter()
        .map(|rel| {
            Ok(EncodeRel {
                id: rel.id,
                rel_type: rel.rel_type.clone(),
                start: rel.start,
                end: rel.end,
                props: props_to_exchange(&rel.properties).map_err(|e| {
                    crate::storage_context(e, format_args!("relationship {}", rel.id))
                })?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(EncodeGraph { nodes, rels })
}

/// The folder's file set once the patch lands: the current files minus
/// the deletes, with the writes' bytes. Every patch path must be one the
/// walk guards — a canonical path inside the folder, outside every
/// hidden directory, that no host aliases to another file, outside the
/// store-reserved files, and selected by the codec (ADR-0863: a written
/// path the folder does not hold yet is offered to its `select` first)
/// — a delete must name a current file, a written path the census does
/// not hold must not exist on disk (a file the load did not read is the
/// user's, never overwritten unjournaled), and a written path may
/// not fold onto another file of the set (one file on a case-insensitive
/// or normalizing filesystem).
fn plan_files(
    target: &StoreTarget,
    class: &FolderFiles<'_>,
    existing: &GuardedFiles,
    writes: Vec<FolderFile>,
    deletes: Vec<String>,
    ontology: Option<&CodecOntology>,
) -> Result<GuardedFiles> {
    let name = class.name();
    let mut planned = existing.clone();
    let mut deleted = BTreeSet::new();
    for path in deletes {
        check_codec_path(class, &path)?;
        if planned.remove(&path).is_none() {
            return Err(folder_error(
                name,
                format!("encode: deletes '{path}', which the folder does not hold"),
            ));
        }
        deleted.insert(path);
    }
    let mut written = BTreeSet::new();
    for FolderFile { path, bytes } in writes {
        check_codec_path(class, &path)?;
        if deleted.contains(&path) || !written.insert(path.clone()) {
            return Err(folder_error(
                name,
                format!("encode: the patch names '{path}' twice"),
            ));
        }
        planned.insert(path, bytes);
    }
    let fresh: Vec<String> = written
        .iter()
        .filter(|path| !existing.contains_key(*path))
        .cloned()
        .collect();
    refuse_unselected(class, &fresh, ontology)?;
    refuse_unread(target, class, &fresh)?;
    refuse_folded_collisions(class, &planned, &written)?;
    Ok(planned)
}

/// A fresh path — written, but not one the census holds — that the disk
/// holds refuses: the load never read the file, so writing it would
/// overwrite the user's bytes without a journal.
fn refuse_unread(target: &StoreTarget, class: &FolderFiles<'_>, fresh: &[String]) -> Result<()> {
    let vfs = target.vfs();
    for path in fresh {
        if vfs.exists(path)? {
            return Err(folder_error(
                class.name(),
                format!(
                    "encode: the patch writes '{path}', which the folder holds but the load did \
                     not read; the folder changed on disk while the database was open; close the \
                     database, let your edits in, and reopen"
                ),
            ));
        }
    }
    Ok(())
}

/// A fresh path — written, but not one of the selected files the
/// census holds — is offered to the codec's `select`; one it does not
/// select refuses.
fn refuse_unselected(
    class: &FolderFiles<'_>,
    fresh: &[String],
    ontology: Option<&CodecOntology>,
) -> Result<()> {
    if fresh.is_empty() {
        return Ok(());
    }
    let chosen = class.select(fresh, ontology)?;
    match fresh.iter().find(|path| !chosen.contains(*path)) {
        Some(path) => Err(folder_error(
            class.name(),
            format!("encode: the patch path '{path}' is not one of the codec's selected files"),
        )),
        None => Ok(()),
    }
}

/// A written path folding onto another planned file refuses: on a
/// case-insensitive or normalizing filesystem the two are one file.
fn refuse_folded_collisions(
    class: &FolderFiles<'_>,
    planned: &GuardedFiles,
    written: &BTreeSet<String>,
) -> Result<()> {
    if written.is_empty() {
        return Ok(());
    }
    let mut by_fold: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for path in planned.keys() {
        by_fold.entry(fold_path(path)).or_default().push(path);
    }
    for path in written {
        let twins = &by_fold[&fold_path(path)];
        if let Some(other) = twins.iter().find(|other| **other != path) {
            return Err(folder_error(
                class.name(),
                format!(
                    "encode: the patch writes '{path}', which is the same file as '{other}' on \
                     a case-insensitive or normalizing filesystem"
                ),
            ));
        }
    }
    Ok(())
}

/// One patch path: the family's patch-path rule, then none of the
/// store's own files.
fn check_codec_path(class: &FolderFiles<'_>, path: &str) -> Result<()> {
    if let Err(reason) = check_patch_path(path) {
        return Err(folder_error(
            class.name(),
            format!(
                "encode: the patch path '{path}' is not a plain path inside the folder: {reason}"
            ),
        ));
    }
    if class.is_store_file(path) {
        return Err(folder_error(
            class.name(),
            format!("encode: the patch path '{path}' is one of the store's own files"),
        ));
    }
    Ok(())
}
