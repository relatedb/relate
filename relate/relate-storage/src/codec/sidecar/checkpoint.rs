//! The folder store's checkpoint passes (ADR-0406 §5, ADR-0834 §6): the
//! guarded census with its external-write guard, and the copy-on-write
//! journaled apply that publishes the planned files and the manifest.

use std::collections::BTreeMap;

use relate_core::Result;

use super::journal;
use super::manifest::{read_manifest, write_manifest, SidecarManifest};
use super::vault::{stats_match, vault_stats, VaultWalk};
use crate::codec::folder::FolderFiles;
use crate::vfs::{atomic_write, Vfs};
use crate::StoreTarget;

/// The guarded files by raw on-disk path, with their bytes.
pub(in crate::codec) type GuardedFiles = BTreeMap<String, Vec<u8>>;

/// The journaled apply's two file sets, each named by its role — the
/// census the checkpoint read off disk and the files it plans — so the
/// two same-shaped maps can never be exchanged at a call site.
pub(in crate::codec) struct ApplyFiles<'a> {
    /// The guarded files on disk before the apply (the census).
    pub(in crate::codec) existing: &'a GuardedFiles,
    /// The guarded files the apply publishes.
    pub(in crate::codec) planned: &'a GuardedFiles,
}

/// The folder store's census (ADR-0406 §5, ADR-0834 §6): read the
/// sidecar, walk the guarded files keyed by raw on-disk path, and run
/// the external-write guard — with a manifest, the guarded files must
/// byte-match the last checkpoint; without one, everything the walk
/// finds was loaded at open, so all of it is engine-owned for this
/// first checkpoint. The walk runs under the class's admission set
/// (ADR-0804); the caller recovered the journal first.
pub(in crate::codec) fn guarded_census(
    target: &StoreTarget,
    class: &FolderFiles<'_>,
) -> Result<(Option<SidecarManifest>, GuardedFiles)> {
    let previous = read_manifest(target, class)?;
    let existing = VaultWalk::new(&*target.vfs(), class).vault()?;
    if let Some(previous) = &previous {
        if !stats_match(&vault_stats(&existing), previous, class) {
            return Err(changed_while_open(class));
        }
    }
    let by_path = existing
        .into_iter()
        .map(|f| (f.walked.path, f.bytes))
        .collect();
    Ok((previous, by_path))
}

/// The external-write guard's refusal (ADR-0406 §5): a guarded file
/// changed on disk while the store was open.
pub(in crate::codec) fn changed_while_open(class: &FolderFiles<'_>) -> relate_core::Error {
    class.error(format!(
        "the {} changed on disk while the database was open; close the database, let your \
         edits in, and reopen (concurrent writers are not merged)",
        class.noun()
    ))
}

/// The folder store's journaled apply (ADR-0406 §5, ADR-0834 §6): the
/// copy-on-write journal of everything about to be overwritten or
/// deleted, the deletions (every existing file — a stale view among
/// them — the plan does not hold), the writes (a file whose bytes are
/// unchanged is skipped), the pruning of every directory the deletions
/// emptied, the manifest published last, the schema text mirror the
/// manifest reflects, then journal removal.
pub(in crate::codec) fn apply_journaled(
    target: &StoreTarget,
    class: &FolderFiles<'_>,
    graph: &dyn relate_engine_api::GraphExport,
    files: ApplyFiles<'_>,
    manifest: SidecarManifest,
) -> Result<()> {
    let ApplyFiles {
        existing: existing_by_path,
        planned,
    } = files;
    let vfs = target.vfs();
    let vfs = &*vfs;
    journal::stage(target, class, existing_by_path, &manifest)?;
    // Deletions BEFORE writes: a case-only key rename plans
    // `Person/Ada.md` over an existing `Person/ada.md` — on a
    // case-insensitive filesystem the two spellings are one physical
    // file, so deleting the stale spelling after the write would
    // unlink the file the write just produced. Deleting first is the
    // one order that is a rename on every filesystem, and the staged
    // journal above restores the old bytes if a write fails after a
    // deletion.
    let deletable: Vec<String> = existing_by_path
        .keys()
        .filter(|path| !planned.contains_key(*path))
        .cloned()
        .collect();
    for path in &deletable {
        vfs.remove_file(path)
            .map_err(|e| class.error(format!("removing {path}: {e}")))?;
    }
    for (path, bytes) in planned {
        // The byte-identical skip compares against the pre-deletion
        // census: an identical file was never stale, so it is still on
        // disk exactly as planned.
        match existing_by_path.get(path) {
            Some(current) if current == bytes => {}
            _ => atomic_write(vfs, path, bytes)?,
        }
    }
    prune_emptied_dirs(vfs, class, &deletable)?;
    let manifest = manifest.with_recorded_mtimes(vfs)?;
    write_manifest(vfs, class, &manifest)?;
    // The shared checkpoint tail (ADR-0481 §4/§5), through the one
    // schema writer every codec's checkpoint shares — never a
    // member-side rendering. The ontology document is read back off
    // the manifest the apply just published (the same string the
    // sidecar records), and the mirror sits under the hidden engine
    // directory beside the sidecar, so the guarded walk, its guard
    // stats, and the journal's staging never see it: like the sidecar
    // itself, it is engine-owned state rewritten wholesale at every
    // checkpoint (byte-identical on an unchanged store, so the
    // idempotent re-checkpoint holds). The mirror lands before the
    // journal is cleared — the ordering the ADR's crash window records.
    crate::schema_files::finish_checkpoint(target, graph, manifest.ontology.as_deref())?;
    journal::clear(target, class)?;
    Ok(())
}

/// Remove every directory the deletions left empty, deepest first, up to
/// the store root: a label directory whose files are all gone goes with
/// them. A directory still holding anything — an attachment, a hidden
/// file, a file the walk excludes — is the user's and stays.
fn prune_emptied_dirs(vfs: &dyn Vfs, class: &FolderFiles<'_>, deleted: &[String]) -> Result<()> {
    let mut dirs: Vec<&str> = deleted.iter().flat_map(|path| ancestors(path)).collect();
    dirs.sort_by(|a, b| {
        b.matches('/')
            .count()
            .cmp(&a.matches('/').count())
            .then(b.cmp(a))
    });
    dirs.dedup();
    for dir in dirs {
        if vfs.exists(dir)? && vfs.list_dir(dir)?.is_empty() {
            vfs.remove_dir_all(dir)
                .map_err(|e| class.error(format!("removing empty directory {dir}: {e}")))?;
        }
    }
    Ok(())
}

/// Every proper ancestor directory of a store-relative path, nearest
/// first.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(move |(at, _)| &path[..at])
        .rev()
}
