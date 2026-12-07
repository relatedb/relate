//! The copy-on-write checkpoint journal (ADR-0406 §5).
//!
//! Before a checkpoint overwrites or deletes the first vault file, the
//! current content of every to-be-touched file is copied under
//! `.relate/checkpoint-journal/<relpath>` and the *intent* — the
//! full new manifest — is written atomically into the journal. An open
//! that finds a journal therefore knows the mismatch it may see is an
//! engine crash, not an external edit, and either rolls forward (the
//! vault already matches the intent: publish it) or back (restore the
//! journaled contents, remove the new files, and let the WAL replay as
//! normal over the old base).

use super::exclude::VaultExclusions;
use super::manifest::{
    write_manifest, VaultManifest, JOURNAL_DIR, JOURNAL_INTENT, JOURNAL_PREIMAGE,
};
use super::vault::{engine_entries, file_name, vault_matches, vault_stats, VaultWalk};
use crate::vfs::{atomic_write, read_to_vec, virt_join, Vfs};
use crate::StoreTarget;
use relate_core::Result;
use relate_markdown as md;
use std::collections::{BTreeMap, BTreeSet};

/// Recover a pending journaled checkpoint, if any (ADR-0406 §5).
pub(super) fn recover(target: &StoreTarget) -> Result<()> {
    let vfs = target.vfs();
    if !vfs.exists(JOURNAL_DIR)? {
        return Ok(());
    }
    if vfs.exists(JOURNAL_INTENT)? {
        let bytes = read_to_vec(&*vfs, JOURNAL_INTENT)?;
        let intent: VaultManifest = serde_json::from_slice(&bytes)
            .map_err(|e| md::vault_error(format!("invalid checkpoint intent: {e}")))?;
        // The crashed checkpoint walked under the exclusion set its own
        // intent manifest records (ADR-0804) — the recovery walk
        // compiles the same set, so the roll-forward comparison sees
        // exactly the file class the intent's stats were recorded over.
        let exclusions = VaultExclusions::of(&intent.exclude);
        let files = VaultWalk::new(&*vfs, &exclusions).vault()?;
        if vault_matches(&vault_stats(&files), &intent) {
            // Everything landed; publish the intent forward.
            write_manifest(&*vfs, &intent)?;
        } else {
            rollback(&*vfs, &intent)?;
        }
    }
    // A journal without an intent crashed before any vault write: the
    // vault is untouched and the old manifest still governs. The journal
    // leaves through the same removal a successful checkpoint's clear
    // performs — the one journal-removal spelling.
    clear(target)
}

/// Restore the journaled old contents, remove files the intent would
/// have created, and leave the old manifest in charge. A file is
/// "newly created" only if it is absent from the journal's pre-image —
/// the paths that existed before the checkpoint began: a file that
/// predates the checkpoint was journaled (or untouched) and is
/// restored, never deleted. The view class joins the deletion
/// candidates with the same class-diff the apply tail's stale-view
/// prune performs: every view file on disk absent from the pre-image
/// is one the crashed checkpoint created — views are regenerated
/// wholesale, never guarded, so `intent.files` never names them.
/// The deletion walks under the intent's own recorded exclusion set
/// (ADR-0804): the crashed run never wrote into an excluded path, so
/// nothing there is its creation to remove — the set compiles inside,
/// from the intent's own record, never handed in by a caller that
/// could substitute the session's open-time set and silently change
/// which files the rollback deletes.
fn rollback(vfs: &dyn Vfs, intent: &VaultManifest) -> Result<()> {
    let exclusions = VaultExclusions::of(&intent.exclude);
    let mut journaled: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    collect_journaled(vfs, JOURNAL_DIR, "", &mut journaled)?;
    let preimage = read_preimage(vfs)?;
    for (relpath, old) in &journaled {
        // A journaled path that a later config edit moved under an
        // exclusion still restores here: the rollback's job is the
        // pre-crash bytes, and the next open's load applies the new
        // exclusion to whatever is on disk.
        atomic_write(vfs, relpath, old)?;
    }
    // One deletion predicate for both candidate classes — the intent's
    // guarded files (which may name never-written paths, hence the
    // exists check) and the on-disk view files the walk just proved
    // exist: a path the crashed checkpoint created (absent from the
    // journal and the pre-image) is removed; a file that predates the
    // checkpoint is restored above, never deleted.
    let remove_created = |path: &str| -> Result<bool> {
        Ok(!journaled.contains_key(path) && !preimage.contains(path) && vfs.exists(path)?)
    };
    for path in intent
        .files
        .keys()
        .cloned()
        .chain(VaultWalk::new(vfs, &exclusions).view_paths()?)
    {
        if remove_created(&path)? {
            vfs.remove_file(&path)
                .map_err(|e| md::vault_error(format!("rolling back new file {path}: {e}")))?;
        }
    }
    Ok(())
}

/// The staged pre-image path set. A journal with an intent but no
/// pre-image is internally inconsistent (the intent is written last)
/// and fails closed rather than guessing which files are new.
fn read_preimage(vfs: &dyn Vfs) -> Result<BTreeSet<String>> {
    let bytes = read_to_vec(vfs, JOURNAL_PREIMAGE)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| md::vault_error(format!("invalid checkpoint pre-image: {e}")))
}

/// Collect every journaled file, keyed by its vault-relative path. The
/// recursion carries the journal-relative directory alongside the
/// on-disk one, so the vault path is joined from the entry name —
/// never re-derived by stripping the journal prefix off the walked
/// path. The traversal is the walk's one engine-owned-tree
/// enumeration (`engine_entries`: sorted, hidden skipped, symlinks
/// refused, the dir/file split the enumeration owns) over the journal
/// directory — state the engine authored wholesale, so it enumerates
/// with no admission policy: every entry under it is restorable vault
/// content by construction (ADR-0804's set governs the vault walk,
/// never the journal's own recovery payload).
fn collect_journaled(
    vfs: &dyn Vfs,
    dir: &str,
    rel_dir: &str,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    let entries = engine_entries(vfs, dir)?;
    for full in entries.dirs {
        let rel = virt_join(rel_dir, file_name(&full));
        collect_journaled(vfs, &full, &rel, out)?;
    }
    for file in entries.files {
        let full = file.path;
        // The journal's own metadata never restores into the vault —
        // rolling either back would write an engine-owned file into the
        // user's vault root.
        if full == JOURNAL_INTENT || full == JOURNAL_PREIMAGE {
            continue;
        }
        let rel = virt_join(rel_dir, file_name(&full));
        out.insert(rel, read_to_vec(vfs, &full)?);
    }
    Ok(())
}

/// Stage the journal: copy the current content of every existing file
/// the checkpoint will overwrite or delete, then write the intent
/// atomically (its presence is the journal's commit point).
pub(super) fn stage(
    target: &StoreTarget,
    existing: &BTreeMap<String, Vec<u8>>,
    manifest: &VaultManifest,
) -> Result<()> {
    let vfs = target.vfs();
    // atomic_write creates each written path's parent chain, so the
    // journal directory materializes with the first staged file (the
    // pre-image at the latest) — no separate create_dir_all pass.
    for (path, old) in existing {
        let touched = match manifest.files.get(path) {
            Some(stat) => stat.differs_from(old),
            None => true, // about to be deleted
        };
        if !touched {
            continue;
        }
        let journal_path = virt_join(JOURNAL_DIR, path);
        atomic_write(&*vfs, &journal_path, old)?;
    }
    // The pre-image precedes the intent (the commit point): every
    // existing path at the moment the checkpoint began.
    let preimage: Vec<&String> = existing.keys().collect();
    let preimage = serde_json::to_vec(&preimage)
        .map_err(|e| md::vault_error(format!("serializing checkpoint pre-image: {e}")))?;
    atomic_write(&*vfs, JOURNAL_PREIMAGE, &preimage)?;
    let intent = serde_json::to_vec(manifest)
        .map_err(|e| md::vault_error(format!("serializing checkpoint intent: {e}")))?;
    atomic_write(&*vfs, JOURNAL_INTENT, &intent)?;
    Ok(())
}

/// Remove the journal after a successful checkpoint.
pub(super) fn clear(target: &StoreTarget) -> Result<()> {
    let vfs = target.vfs();
    if vfs.exists(JOURNAL_DIR)? {
        vfs.remove_dir_all(JOURNAL_DIR)
            .map_err(|e| md::vault_error(format!("removing checkpoint journal: {e}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
