//! The folder codec host (ADR-0834): a folder of foreign files is the
//! snapshot of a live store, read and written through a [`FolderCodec`]
//! the open supplies.
//!
//! The host is the sidecar family's second member: the `.relate/`
//! sidecar, the stat-first and dirty-WAL guards, the copy-on-write
//! journal and the byte-identical skip are the family's shared
//! machinery ([`super::sidecar`]), over the codec's files. The codec
//! speaks keys; the host owns engine ids through the sidecar's key maps.
//! The store's own files — the store config and the committed ontology
//! (ADR-0837 §3) — are guarded beside the codec's, never its data; a
//! codec that asks for it receives the ontology, parsed from the bytes
//! the guarded walk read, on every call. The codec selects its files
//! from every walked path, hidden files included (ADR-0863): the load
//! reads only the selected ones, and they are the store's guarded set
//! until the next load. The encode half ([`encode`]) serves the
//! checkpoint and the commit gate.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use relate_core::{Error, PropertyMap, Result};
use relate_engine_api::CheckpointTheater;
use relate_model::folder_codec::{
    CodecGraph, CodecOntology, EncodeGraph, FolderCodecError, FolderFile, FolderPatch,
};

use super::catalog::CatalogWire;
use super::committed_ontology::{read_committed_guarded, CommittedOntology};
use super::convert::props_to_cypher_json;
use super::exclude::VaultExclusions;
use super::paths::{fold_path, is_printable_name, is_reserved_root_file};
use super::sidecar::{
    file_name, pending_journal_paths, read_manifest_core, recover, FileStat, FolderIdentity,
    GuardedClass, GuardedFiles, IdAssigner, NoExtension, SidecarCodec, SidecarFamily,
    SidecarManifest, SidecarMember, SidecarVoice, WalkScope,
};
use crate::StoreTarget;

/// A folder format's codec (ADR-0834 §1): selects the folder's files it
/// reads (ADR-0863), decodes them into a keyed graph and encodes a
/// checkpoint into a patch of those files. A codec never touches the
/// disk — the host reads the files it selects, and applies the patch it
/// answers with under the journal and the external-write guard. A
/// refusal or a failure to answer is a [`FolderCodecError`]; the host
/// fails the open or the checkpoint closed on every one.
pub trait FolderCodec: Send + Sync + fmt::Debug {
    /// The codec's name, recorded in the sidecar as `codec_name`; a store
    /// reopens only with the codec of that name.
    fn name(&self) -> &str;
    /// The codec's version, recorded in the sidecar as `codec_version`.
    fn version(&self) -> &str;
    /// Whether the codec asks for the store's committed ontology
    /// (ADR-0837 §3); only a codec that does is handed it.
    fn wants_ontology(&self) -> bool;
    /// The offered `/`-separated folder-relative paths the codec reads
    /// (ADR-0863), each decided on its path alone: the load offers every
    /// walked file, and a patch's new path is offered before it is
    /// written. Hidden files are offered; files under hidden directories
    /// (`.relate/` among them) and the store's own files (`relate.yaml`,
    /// `relate.loaded.yaml`, the committed ontology) never are. An answer
    /// outside the offer refuses.
    fn select(
        &self,
        paths: &[String],
        ontology: Option<&CodecOntology>,
    ) -> std::result::Result<Vec<String>, FolderCodecError>;
    /// Decode every codec file into a graph whose node keys are unique
    /// and stable across reloads of unchanged files. `ontology` is the
    /// store's committed ontology in its canonical JSON form when the
    /// codec asks for it and the store has one.
    fn decode(
        &self,
        files: &[FolderFile],
        ontology: Option<&CodecOntology>,
    ) -> std::result::Result<CodecGraph, FolderCodecError>;
    /// Encode a graph over the files as last loaded: the full new bytes
    /// of every changed file, the paths to delete, and the key of every
    /// node that had none or whose key changed. The host encodes at
    /// every commit to validate it (ADR-0837 §1) and at checkpoint to
    /// write it; a refusal reaches the engine as
    /// [`Error::CodecRefused`].
    fn encode(
        &self,
        files: &[FolderFile],
        graph: &EncodeGraph,
        ontology: Option<&CodecOntology>,
    ) -> std::result::Result<FolderPatch, FolderCodecError>;
}

/// A folder store's error, naming the codec.
fn folder_error(codec: &str, message: impl Into<String>) -> Error {
    Error::storage(format!("folder codec '{codec}': {}", message.into()))
}

/// A codec call's failure as the engine's error — the one mapping of a
/// [`FolderCodecError`]: a refusal is the typed [`Error::CodecRefused`],
/// its kind kept; a transport failure names the codec and the step that
/// raised it before its words.
fn codec_failure(codec: &str, step: &str, error: FolderCodecError) -> Error {
    match error {
        FolderCodecError::Codec(refusal) => Error::codec_refused(codec, refusal),
        FolderCodecError::Transport(message) => folder_error(codec, format!("{step}: {message}")),
    }
}

/// An engine-side failure inside a folder step, with the codec and the
/// step before its message.
fn folder_context(codec: &str, step: impl fmt::Display, error: Error) -> Error {
    crate::storage_context(error, format_args!("folder codec '{codec}': {step}"))
}

/// A folder store's guarded class (ADR-0834 §6, ADR-0837 §3): the files
/// its codec selected (ADR-0863), plus the store's own files — the
/// store-reserved root files and the file the ontology locator names —
/// which the external-write guard covers but the codec never sees as
/// data and never patches. Hidden files walk, hidden directories never;
/// no generated views, the folder noun, errors naming the codec.
struct FolderFiles<'a> {
    codec: &'a dyn FolderCodec,
    locator: Option<String>,
    selection: Selection,
}

/// Which walked files a folder class admits as the codec's.
enum Selection {
    /// Every file a path can name — the candidates the load offers the
    /// codec's `select`. A name carrying a control byte is no candidate:
    /// no patch could ever write it back.
    Candidates,
    /// The files the codec selected.
    Chosen(Arc<BTreeSet<String>>),
}

impl<'a> FolderFiles<'a> {
    fn new(codec: &'a dyn FolderCodec, locator: Option<&str>, selection: Selection) -> Self {
        Self {
            codec,
            locator: locator.map(str::to_owned),
            selection,
        }
    }

    /// The folder store's guarded class: the codec its open supplied,
    /// the locator and the selection its load resolved.
    fn of(open: &'a FolderOpen) -> Result<Self> {
        let LoadedFolder { locator, selection } = open.resolved()?;
        Ok(Self {
            codec: open.codec(),
            locator,
            selection: Selection::Chosen(selection),
        })
    }

    /// Whether `path` is one of the codec's selected files.
    fn is_selected(&self, path: &str) -> bool {
        match &self.selection {
            Selection::Candidates => is_printable_name(file_name(path)),
            Selection::Chosen(chosen) => chosen.contains(path),
        }
    }

    /// Recover a pending checkpoint journal (ADR-0406 §5). With an intent
    /// pending, the recovery walk admits this class's selection (none
    /// before the load selected) widened by every path the journal names
    /// — the intent's files and the pre-image's — so roll-forward needs
    /// the folder to match the intent exactly, a file it was to delete
    /// gone, exactly as a walk of every codec file would.
    fn recover(&self, target: &StoreTarget) -> Result<()> {
        let Some(mut paths) = pending_journal_paths(target, self)? else {
            return recover(target, self);
        };
        if let Selection::Chosen(chosen) = &self.selection {
            paths.extend(chosen.iter().cloned());
        }
        let widened = Selection::Chosen(Arc::new(paths));
        recover(
            target,
            &FolderFiles::new(self.codec, self.locator.as_deref(), widened),
        )
    }

    /// The codec's selection among `offered` (ADR-0863): a path it
    /// answers that was not offered refuses, as a protocol failure.
    fn select(
        &self,
        offered: &[String],
        ontology: Option<&CodecOntology>,
    ) -> Result<BTreeSet<String>> {
        let name = self.name();
        let answered = self
            .codec
            .select(offered, ontology)
            .map_err(|e| codec_failure(name, "select", e))?;
        let offered: BTreeSet<&str> = offered.iter().map(String::as_str).collect();
        if let Some(stray) = answered
            .iter()
            .find(|path| !offered.contains(path.as_str()))
        {
            return Err(folder_error(
                name,
                format!("select: the codec answered '{stray}', which the host did not offer"),
            ));
        }
        Ok(answered.into_iter().collect())
    }

    /// Whether `path` is one of the store's own files — the locator's
    /// file matched under the family's path fold, as the filesystem
    /// resolves it, like the reserved root files.
    fn is_store_file(&self, path: &str) -> bool {
        is_reserved_root_file(path)
            || self
                .locator
                .as_deref()
                .is_some_and(|locator| fold_path(locator) == fold_path(path))
    }

    /// The guarded files split once: the store's own files, and the
    /// codec's data files — the only ones the codec ever sees.
    fn split(&self, files: GuardedFiles) -> (GuardedFiles, Vec<FolderFile>) {
        let (store, data): (GuardedFiles, GuardedFiles) = files
            .into_iter()
            .partition(|(path, _)| self.is_store_file(path));
        let data = data
            .into_iter()
            .map(|(path, bytes)| FolderFile { path, bytes })
            .collect();
        (store, data)
    }

    /// The store's committed ontology, resolved and validated over the
    /// store files the guarded walk just read (ADR-0837 §3).
    fn committed(
        &self,
        target: &StoreTarget,
        store_files: &GuardedFiles,
    ) -> Result<Option<CommittedOntology>> {
        read_committed_guarded(&*target.vfs(), self.locator.as_deref(), store_files)
    }

    /// The committed ontology as the codec receives it — the one
    /// `wants_ontology` gate: only a codec that asks for it is handed
    /// it, and `committed` is resolved only then.
    fn for_codec<B: Borrow<CommittedOntology>>(
        &self,
        committed: impl FnOnce() -> Result<Option<B>>,
    ) -> Result<Option<CodecOntology>> {
        if !self.codec.wants_ontology() {
            return Ok(None);
        }
        committed()?
            .map(|ontology| ontology.borrow().canonical_value().map(CodecOntology))
            .transpose()
    }
}

impl FolderFiles<'_> {
    /// The identity the sidecar records for this codec.
    fn identity(&self) -> SidecarCodec {
        SidecarCodec::Folder(FolderIdentity {
            name: self.codec.name().to_string(),
            version: self.codec.version().to_string(),
        })
    }

    fn name(&self) -> &str {
        self.codec.name()
    }
}

impl SidecarVoice for FolderFiles<'_> {
    fn member(&self) -> SidecarMember {
        SidecarMember::Folder
    }

    fn error(&self, message: String) -> Error {
        folder_error(self.codec.name(), message)
    }
}

impl GuardedClass for FolderFiles<'_> {
    /// The store's own files — the reserved root files and the
    /// ontology locator, guarded but never the codec's data — and the
    /// codec's selection.
    fn admits(&self, path: &str) -> bool {
        self.is_store_file(path) || self.is_selected(path)
    }

    fn is_view(&self, _path: &str) -> bool {
        false
    }

    fn scope(&self) -> WalkScope {
        WalkScope::WithHiddenFiles
    }

    fn exclusions(&self) -> &VaultExclusions {
        VaultExclusions::empty()
    }
}

impl SidecarFamily for FolderFiles<'_> {
    type Ext = NoExtension;
}

/// The folder store's sidecar manifest.
type FolderManifest = SidecarManifest<NoExtension>;

/// The folder open this store's open supplied. A store whose open
/// supplied none fails closed, naming the codec its sidecar records.
fn require_open(target: &StoreTarget) -> Result<&FolderOpen> {
    if let Some(open) = target.folder() {
        return Ok(open);
    }
    let recorded = read_manifest_core(target)?.map(|manifest| manifest.codec);
    Err(Error::storage(match recorded {
        Some(SidecarCodec::Folder(identity)) => format!(
            "the store is a folder store written by codec '{}'; open it with that codec",
            identity.name
        ),
        Some(SidecarCodec::Markdown) | None => {
            "a folder store opens only with a folder codec".to_string()
        }
    }))
}

/// The codec name a folder store's sidecar records (ADR-0834 §2), so a
/// host can resolve that codec when an open names none. `None` when `dir`
/// holds no folder-store sidecar.
#[cfg(not(target_arch = "wasm32"))]
pub fn recorded_folder_codec(dir: &std::path::Path) -> Result<Option<String>> {
    use super::sidecar::{probe_manifest_at, ManifestProbe, SidecarSpelling};
    Ok(match probe_manifest_at(dir, SidecarSpelling::Adopted)? {
        ManifestProbe::Sidecar {
            codec: SidecarCodec::Folder(identity),
            ..
        } => Some(identity.name),
        ManifestProbe::Sidecar {
            codec: SidecarCodec::Markdown,
            ..
        }
        | ManifestProbe::Absent
        | ManifestProbe::Other(_)
        | ManifestProbe::Unparseable(_) => None,
    })
}

/// A sidecar written by another codec refuses: its keys and files are
/// that codec's. `None` is a store with no sidecar yet.
fn check_identity(class: &FolderFiles<'_>, recorded: Option<&SidecarCodec>) -> Result<()> {
    match recorded {
        None => Ok(()),
        Some(SidecarCodec::Folder(identity)) if identity.name == class.name() => Ok(()),
        Some(SidecarCodec::Folder(identity)) => Err(Error::storage(format!(
            "the store is a folder store written by codec '{}', not '{}'",
            identity.name,
            class.name()
        ))),
        // Both readers are the folder member's own (`read_manifest`,
        // `guarded_census`), which refuse another member's sidecar first.
        Some(SidecarCodec::Markdown) => Err(Error::internal(
            "the folder sidecar reader admitted a markdown sidecar",
        )),
    }
}

/// The folder store's open tail: the sidecar family's dirty-WAL guard
/// and deferred re-baseline (ADR-0406 §5, ADR-0834 §6), under no
/// exclusion set — `markdown.exclude` is the markdown codec's own
/// (ADR-0804), so the guard walks exactly the files the load admitted.
pub(crate) fn finish_open(target: &StoreTarget, tail: super::OpenTail) -> Result<()> {
    let class = FolderFiles::of(require_open(target)?)?;
    super::sidecar::finish_open(target, &class, tail)
}

/// The folder store's snapshot bytes: the family's metadata-only sum
/// over the codec's files.
pub(crate) fn snapshot_data_bytes(target: &StoreTarget) -> Result<u64> {
    let class = FolderFiles::of(require_open(target)?)?;
    super::sidecar::snapshot_data_bytes(target, &class)
}

/// The checkpoint envelope a folder sidecar records beside its files
/// and ids — the checkpoint's from-scratch fields (the load's
/// re-baseline carries its sidecar's forward instead).
struct Envelope {
    checkpoint_lsn: u64,
    commit_ts: u64,
    value_encoding: Option<u64>,
    catalog: CatalogWire,
    theater: Option<CheckpointTheater>,
    ontology: Option<String>,
}

/// The stable ids a folder sidecar records: every node key's id, every
/// relationship identity's id, and both allocator heads.
struct StableIds {
    nodes: IdAssigner,
    rels: IdAssigner,
}

/// The sidecar a checkpoint publishes, built from scratch: the codec's
/// identity, the envelope, the guarded files' stats and the stable ids.
/// A folder store declares no exclusion set and is never read-only.
fn folder_manifest(
    class: &FolderFiles<'_>,
    envelope: Envelope,
    files: BTreeMap<String, FileStat>,
    ids: StableIds,
) -> FolderManifest {
    let Envelope {
        checkpoint_lsn,
        commit_ts,
        value_encoding,
        catalog,
        theater,
        ontology,
    } = envelope;
    SidecarManifest {
        codec: class.identity(),
        checkpoint_lsn,
        commit_ts,
        value_encoding,
        next_node_id: ids.nodes.next_id(),
        next_rel_id: ids.rels.next_id(),
        catalog,
        theater,
        read_only: false,
        ontology,
        ext: NoExtension {},
        exclude: Vec::new(),
        files,
        node_ids: ids.nodes.into_ids(),
        rel_ids: ids.rels.into_ids(),
    }
}

/// A relationship's identity inputs (ADR-0834 §4): its endpoint keys,
/// its type and its persisted properties. The derived order ranks equal
/// triples by their properties, so load and checkpoint reach the same
/// identity whatever order the codec emits relationships in.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct RelKey<'a> {
    start: &'a str,
    rel_type: &'a str,
    end: &'a str,
    props: String,
}

impl<'a> RelKey<'a> {
    /// The one constructor: the properties as persisted, keys sorted at
    /// every level.
    fn new(start: &'a str, rel_type: &'a str, end: &'a str, props: &PropertyMap) -> Result<Self> {
        let mut json = serde_json::Value::Object(props_to_cypher_json(props)?);
        json.sort_all_objects();
        Ok(Self {
            start,
            rel_type,
            end,
            props: json.to_string(),
        })
    }

    fn rel_type(&self) -> &'a str {
        self.rel_type
    }

    fn triple(&self) -> (&'a str, &'a str, &'a str) {
        (self.start, self.rel_type, self.end)
    }

    /// The identity string the sidecar keys the relationship's id by:
    /// the triple and the ordinal among equal triples, JSON-encoded, so
    /// no key or type spelling can make two identities collide.
    fn identity(&self, ordinal: usize) -> String {
        serde_json::to_string(&(self.start, self.rel_type, self.end, ordinal))
            .expect("strings and an integer always serialize")
    }
}

impl<'a> AsRef<RelKey<'a>> for RelKey<'a> {
    fn as_ref(&self) -> &RelKey<'a> {
        self
    }
}

/// The identities of `rels`, in their order. An ordinal ranks a
/// relationship among its equal triples by its persisted properties,
/// then by position, so only fully identical relationships fall back to
/// position.
fn rel_identities<'k>(rels: &[impl AsRef<RelKey<'k>>]) -> Vec<String> {
    let rels: Vec<&RelKey<'k>> = rels.iter().map(AsRef::as_ref).collect();
    let mut order: Vec<usize> = (0..rels.len()).collect();
    order.sort_by(|&a, &b| rels[a].cmp(rels[b]).then(a.cmp(&b)));
    let mut identities = vec![String::new(); rels.len()];
    for run in order.chunk_by(|&a, &b| rels[a].triple() == rels[b].triple()) {
        for (ordinal, &index) in run.iter().enumerate() {
            identities[index] = rels[index].identity(ordinal);
        }
    }
    identities
}

fn sorted_labels(labels: &[String]) -> Vec<String> {
    let mut labels = labels.to_vec();
    labels.sort();
    labels.dedup();
    labels
}
mod encode;
mod load;
mod state;

pub(crate) use encode::checkpoint_at;
pub use encode::validate_commit;
pub(crate) use load::load_with_checkpoint_lsn;
use state::LoadedFolder;
pub use state::{FolderKeys, FolderOpen};

#[cfg(test)]
mod tests;
