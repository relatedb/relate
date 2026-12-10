//! The checkpoint passes every sidecar member shares (ADR-0406 §5,
//! ADR-0834 §6): the guarded census with its external-write guard, and
//! the copy-on-write journaled apply that publishes a member's planned
//! files and its manifest.

use std::collections::BTreeMap;

use relate_core::Result;

use super::journal;
use super::manifest::{read_manifest, write_manifest, SidecarManifest};
use super::vault::{vault_matches, vault_stats, VaultWalk};
use super::{SidecarFamily, SidecarVoice};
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

/// The census every sidecar member shares (ADR-0406 §5, ADR-0834 §6):
/// recover the journal, read the sidecar, walk the guarded files keyed
/// by raw on-disk path, and run the external-write guard — with a
/// manifest, the guarded files must byte-match the last checkpoint;
/// without one, everything the walk finds was loaded at open, so all
/// of it is engine-owned for this first checkpoint. The walk runs
/// under the family's admission set (ADR-0804; a folder store's is
/// empty — `markdown.exclude` is the markdown codec's own).
pub(in crate::codec) fn guarded_census<F: SidecarFamily>(
    target: &StoreTarget,
    family: &F,
) -> Result<(Option<SidecarManifest<F::Ext>>, GuardedFiles)> {
    journal::recover(target, family)?;
    let previous = read_manifest::<F::Ext>(target, family)?;
    let existing = VaultWalk::new(&*target.vfs(), family).vault()?;
    if let Some(previous) = &previous {
        if !vault_matches(&vault_stats(&existing), previous) {
            return Err(family.error(format!(
                "the {} changed on disk while the database was open; close the database, let \
                 your edits in, and reopen (concurrent writers are not merged)",
                family.noun()
            )));
        }
    }
    let by_path = existing
        .into_iter()
        .map(|f| (f.walked.path, f.bytes))
        .collect();
    Ok((previous, by_path))
}

/// The journaled apply every sidecar member shares (ADR-0406 §5,
/// ADR-0834 §6): the copy-on-write journal of everything about to be
/// overwritten or deleted, the deletions (every existing file the plan
/// does not hold), the writes (a file whose bytes are unchanged is
/// skipped), the member's `tidy` pass, the manifest published last,
/// the schema text mirror the manifest reflects, then journal removal.
/// The manifest is the family's own record type, so a member's
/// extension can never be published under another member's class.
pub(in crate::codec) fn apply_journaled<F: SidecarFamily>(
    target: &StoreTarget,
    family: &F,
    graph: &dyn relate_engine_api::GraphExport,
    files: ApplyFiles<'_>,
    manifest: SidecarManifest<F::Ext>,
    tidy: impl FnOnce(&dyn Vfs) -> Result<()>,
) -> Result<()> {
    let ApplyFiles {
        existing: existing_by_path,
        planned,
    } = files;
    let vfs = target.vfs();
    let vfs = &*vfs;
    let class: &dyn SidecarVoice = family;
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
    for path in deletable {
        vfs.remove_file(&path)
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
    tidy(vfs)?;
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
