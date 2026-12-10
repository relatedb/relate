//! The copy-on-write checkpoint journal (ADR-0406 §5, ADR-0834 §6).
//!
//! Before a checkpoint overwrites or deletes the first guarded file,
//! the current content of every to-be-touched file is copied under
//! `.relate/checkpoint-journal/.staged/<relpath>` and the *intent* —
//! the full new manifest — is written atomically into the journal. A
//! journal an older engine wrote staged at
//! `.relate/checkpoint-journal/<relpath>` and recovers too. An open
//! that finds a journal therefore knows the mismatch it may see is an
//! engine crash, not an external edit, and either rolls forward (the
//! store already matches the intent: publish it) or back (restore the
//! journaled contents, remove the new files, and let the WAL replay as
//! normal over the old base).

use super::super::exclude::VaultExclusions;
use super::super::paths::{aliased_parent, check_store_path};
use super::layout::{JOURNAL_DIR, JOURNAL_INTENT, JOURNAL_PREIMAGE, JOURNAL_STAGED};
use super::manifest::{write_manifest, NoExtension, SidecarManifest};
use super::vault::{engine_entries, file_name, vault_matches, vault_stats, VaultWalk};
use super::{GuardedClass, SidecarFamily, SidecarVoice};
use crate::vfs::{atomic_write, read_to_vec, virt_join, Vfs};
use crate::StoreTarget;
use relate_core::Result;
use std::collections::{BTreeMap, BTreeSet};

/// Recover a pending journaled checkpoint, if any (ADR-0406 §5), over
/// the family's guarded class.
pub(in crate::codec) fn recover<F: SidecarFamily>(target: &StoreTarget, family: &F) -> Result<()> {
    let vfs = target.vfs();
    if !vfs.exists(JOURNAL_DIR)? {
        return Ok(());
    }
    if vfs.exists(JOURNAL_INTENT)? {
        let intent: SidecarManifest<F::Ext> = read_intent(&*vfs, family)?;
        // The crashed checkpoint walked under the exclusion set its own
        // intent manifest records (ADR-0804) — the recovery walk
        // compiles the same set, so the roll-forward comparison sees
        // exactly the file class the intent's stats were recorded over.
        let exclusions = VaultExclusions::of(&intent.exclude);
        let files = VaultWalk::under(&*vfs, family, &exclusions).vault()?;
        if vault_matches(&vault_stats(&files), &intent) {
            // Everything landed; publish the intent forward, its stats
            // completed with the mtimes the apply would have recorded.
            write_manifest(&*vfs, family, &intent.with_recorded_mtimes(&*vfs)?)?;
        } else {
            rollback(&*vfs, &intent, family)?;
        }
    }
    // A journal without an intent crashed before any store write: the
    // store is untouched and the old manifest still governs. The journal
    // leaves through the same removal a successful checkpoint's clear
    // performs — the one journal-removal spelling.
    clear(target, family)
}

/// Every path a pending checkpoint names — the files its intent records
/// and the files its pre-image held — or `None` when no intent is
/// pending: for a member whose guarded class is a selection (a folder
/// store's, ADR-0863), the paths its recovery walk must also admit, so
/// a file the crashed checkpoint was to delete still counts as on disk.
pub(in crate::codec) fn pending_journal_paths(
    target: &StoreTarget,
    class: &dyn SidecarVoice,
) -> Result<Option<BTreeSet<String>>> {
    let vfs = target.vfs();
    if !vfs.exists(JOURNAL_INTENT)? {
        return Ok(None);
    }
    let intent: SidecarManifest<NoExtension> = read_intent(&*vfs, class)?;
    let mut paths = read_preimage(&*vfs, class)?;
    paths.extend(intent.files.into_keys());
    Ok(Some(paths))
}

/// The pending intent, in the sidecar manifest's one wire type, every
/// file it names trusted as a store path ([`trust_journal_path`]).
fn read_intent<X: serde::de::DeserializeOwned>(
    vfs: &dyn Vfs,
    class: &dyn SidecarVoice,
) -> Result<SidecarManifest<X>> {
    let intent: SidecarManifest<X> = read_record(vfs, class, JOURNAL_INTENT)?;
    for path in intent.files.keys() {
        trust_journal_path(vfs, class, JOURNAL_INTENT, path)?;
    }
    Ok(intent)
}

/// A store path an on-disk journal record names, trusted before
/// recovery stats, writes or deletes it: the records are store content
/// a clone can carry from an untrusted source, so each path must pass
/// the store path rule ([`check_store_path`]: canonical, root-relative,
/// no hidden directory, no engine directory) and reach the root
/// through plain directories only ([`aliased_parent`], the VFS's
/// no-follow stat) — a `..` key or a key under a symlinked directory
/// would reach a host file outside the store. Refused naming the
/// record and the key.
fn trust_journal_path(
    vfs: &dyn Vfs,
    class: &dyn SidecarVoice,
    record: &str,
    path: &str,
) -> Result<()> {
    if let Err(reason) = check_store_path(path) {
        return Err(class.error(format!(
            "checkpoint journal record {record} names '{path}', which is not a store path: \
             {reason}"
        )));
    }
    if let Some(parent) = aliased_parent(vfs, path)? {
        return Err(class.error(format!(
            "checkpoint journal record {record} names '{path}', whose parent '{parent}' is not \
             a plain directory (symlinks refused)"
        )));
    }
    Ok(())
}

/// One journal record (the intent, in the sidecar manifest's one wire
/// type, or the pre-image path set), parsed and refused in the member's
/// words naming the record — the journal's one record-read policy.
fn read_record<T: serde::de::DeserializeOwned>(
    vfs: &dyn Vfs,
    class: &dyn SidecarVoice,
    record: &str,
) -> Result<T> {
    serde_json::from_slice(&read_to_vec(vfs, record)?)
        .map_err(|e| class.error(format!("invalid checkpoint journal record {record}: {e}")))
}

/// Restore the journaled old contents, remove files the intent would
/// have created, and leave the old manifest in charge. A file is
/// "newly created" only if it is absent from the journal's pre-image —
/// the paths that existed before the checkpoint began: a file that
/// predates the checkpoint was journaled (or untouched) and is
/// restored, never deleted. The class's view files join the deletion
/// candidates with the same class-diff the markdown apply tail's
/// stale-view prune performs: every view file on disk absent from the
/// pre-image is one the crashed checkpoint created — views are
/// regenerated wholesale, never guarded, so `intent.files` never names
/// them; a folder store's class has no views, so its rollback never
/// deletes a file it did not guard. The deletion walks under the
/// intent's own recorded exclusion set (ADR-0804): the crashed run
/// never wrote into an excluded path, so nothing there is its creation
/// to remove — the set compiles inside, from the intent's own record,
/// never handed in by a caller that could substitute the session's
/// open-time set and silently change which files the rollback deletes.
fn rollback<X>(vfs: &dyn Vfs, intent: &SidecarManifest<X>, class: &dyn GuardedClass) -> Result<()> {
    let exclusions = VaultExclusions::of(&intent.exclude);
    let journaled = journaled_files(vfs, class)?;
    let preimage = read_preimage(vfs, class)?;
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
        .chain(VaultWalk::under(vfs, class, &exclusions).view_paths()?)
    {
        if remove_created(&path)? {
            vfs.remove_file(&path)
                .map_err(|e| class.error(format!("rolling back new file {path}: {e}")))?;
        }
    }
    Ok(())
}

/// The staged pre-image path set. A journal with an intent but no
/// pre-image is internally inconsistent (the intent is written last)
/// and fails closed rather than guessing which files are new.
fn read_preimage(vfs: &dyn Vfs, class: &dyn SidecarVoice) -> Result<BTreeSet<String>> {
    let preimage: BTreeSet<String> = read_record(vfs, class, JOURNAL_PREIMAGE)?;
    for path in &preimage {
        trust_journal_path(vfs, class, JOURNAL_PREIMAGE, path)?;
    }
    Ok(preimage)
}

/// Every journaled file's old bytes, keyed by its store-relative path:
/// staged under [`JOURNAL_STAGED`] — or, for a journal an older engine
/// staged at the journal root, under [`JOURNAL_DIR`] beside the
/// journal's own records, which never restore. A journal is one layout
/// or the other: the staged subtree's presence decides, and the older
/// layout can never hold it (its staged paths are never hidden).
fn journaled_files(vfs: &dyn Vfs, class: &dyn GuardedClass) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut journaled = BTreeMap::new();
    let staged_root = if vfs.exists(JOURNAL_STAGED)? {
        collect_journaled(vfs, class, JOURNAL_STAGED, "", &mut journaled)?;
        JOURNAL_STAGED
    } else {
        collect_journaled(vfs, class, JOURNAL_DIR, "", &mut journaled)?;
        // The journal's own records never restore into the store —
        // rolling either back would write an engine-owned file into
        // the user's store root.
        for record in [JOURNAL_INTENT, JOURNAL_PREIMAGE] {
            journaled.remove(file_name(record));
        }
        JOURNAL_DIR
    };
    for path in journaled.keys() {
        trust_journal_path(vfs, class, staged_root, path)?;
    }
    Ok(journaled)
}

/// Collect every journaled file under `dir`, keyed by its
/// store-relative path. The recursion carries the journal-relative
/// directory alongside the on-disk one, so the store path is joined
/// from the entry name — never re-derived by stripping the journal
/// prefix off the walked path. The traversal is the walk's one
/// engine-owned-tree enumeration (`engine_entries`: sorted, hidden
/// entries as the class's scope walks them, symlinks refused, the
/// dir/file split the enumeration owns) over the journal directory —
/// state the engine authored wholesale, so it enumerates
/// with no admission policy: every entry under it is restorable store
/// content by construction (ADR-0804's set governs the guarded walk,
/// never the journal's own recovery payload).
fn collect_journaled(
    vfs: &dyn Vfs,
    class: &dyn GuardedClass,
    dir: &str,
    rel_dir: &str,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    let entries = engine_entries(vfs, class, dir)?;
    for full in entries.dirs {
        let rel = virt_join(rel_dir, file_name(&full));
        collect_journaled(vfs, class, &full, &rel, out)?;
    }
    for file in entries.files {
        let full = file.path;
        let rel = virt_join(rel_dir, file_name(&full));
        out.insert(rel, read_to_vec(vfs, &full)?);
    }
    Ok(())
}

/// Stage the journal: copy the current content of every existing file
/// the checkpoint will overwrite or delete, then write the intent
/// atomically (its presence is the journal's commit point).
pub(super) fn stage<X: serde::Serialize>(
    target: &StoreTarget,
    class: &dyn SidecarVoice,
    existing: &BTreeMap<String, Vec<u8>>,
    manifest: &SidecarManifest<X>,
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
        let journal_path = virt_join(JOURNAL_STAGED, path);
        atomic_write(&*vfs, &journal_path, old)?;
    }
    // The pre-image precedes the intent (the commit point): every
    // existing path at the moment the checkpoint began.
    let preimage: Vec<&String> = existing.keys().collect();
    let preimage = serde_json::to_vec(&preimage)
        .map_err(|e| class.error(format!("serializing checkpoint pre-image: {e}")))?;
    atomic_write(&*vfs, JOURNAL_PREIMAGE, &preimage)?;
    let intent = serde_json::to_vec(manifest)
        .map_err(|e| class.error(format!("serializing checkpoint intent: {e}")))?;
    atomic_write(&*vfs, JOURNAL_INTENT, &intent)?;
    Ok(())
}

/// Remove the journal after a successful checkpoint.
pub(super) fn clear(target: &StoreTarget, class: &dyn SidecarVoice) -> Result<()> {
    let vfs = target.vfs();
    if vfs.exists(JOURNAL_DIR)? {
        vfs.remove_dir_all(JOURNAL_DIR)
            .map_err(|e| class.error(format!("removing checkpoint journal: {e}")))?;
    }
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::codec::sidecar::manifest::{FileStat, SidecarCodec};
    use crate::codec::sidecar::{SidecarMember, WalkScope, ENGINE_DIR};
    use crate::codec::SnapshotCodecKind;

    /// A folder-shaped class: every file is guarded, hidden ones too.
    struct EveryFile;

    impl SidecarVoice for EveryFile {
        fn member(&self) -> SidecarMember {
            SidecarMember::Folder
        }
        fn error(&self, message: String) -> relate_core::Error {
            relate_core::Error::storage(message)
        }
    }

    impl GuardedClass for EveryFile {
        fn admits(&self, _path: &str) -> bool {
            true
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

    impl SidecarFamily for EveryFile {
        type Ext = NoExtension;
    }

    /// A store file spelled like one of the journal's own records — a
    /// folder store's root `intent.json` or `preimage.json` — stages
    /// under the staged subtree, never over the record: a crashed
    /// checkpoint that touched it rolls back to its old bytes, and so
    /// does a touched hidden file.
    #[test]
    fn a_root_file_named_like_a_journal_record_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::parse_uri_with_options(
            dir.path().to_str().unwrap(),
            None,
            Some(SnapshotCodecKind::Markdown),
        )
        .unwrap();
        let vfs = store.vfs();
        let old: BTreeMap<String, Vec<u8>> = [
            ("intent.json", &b"user intent"[..]),
            ("preimage.json", b"user preimage"),
            (".env", b"KEY=old"),
            ("notes.txt", b"untouched"),
        ]
        .into_iter()
        .map(|(path, bytes)| (path.to_string(), bytes.to_vec()))
        .collect();
        for (path, bytes) in &old {
            atomic_write(&*vfs, path, bytes).unwrap();
        }
        let mut intent = SidecarManifest::bootstrap(SidecarCodec::Markdown, NoExtension::default());
        intent.files = old
            .iter()
            .map(|(path, bytes)| (path.clone(), FileStat::of(bytes)))
            .collect();
        for path in ["intent.json", "preimage.json", ".env"] {
            intent.files.insert(path.to_string(), FileStat::of(b"new"));
        }
        stage(&store, &EveryFile, &old, &intent).unwrap();
        // The crash: the first two writes landed, the third did not.
        atomic_write(&*vfs, "intent.json", b"new").unwrap();
        atomic_write(&*vfs, ".env", b"new").unwrap();

        recover(&store, &EveryFile).unwrap();
        for (path, bytes) in &old {
            assert_eq!(&read_to_vec(&*vfs, path).unwrap(), bytes, "{path} restored");
        }
        assert!(!vfs.exists(JOURNAL_DIR).unwrap());
        assert!(vfs.exists(ENGINE_DIR).unwrap());
    }
}
