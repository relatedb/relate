//! Journal-recovery tests (ADR-0406 §5/§7): the crash-window contract —
//! roll forward when everything landed, roll back (node files and the
//! view class alike) when it did not.

use std::collections::BTreeMap;

use super::super::record::VaultManifest;
use super::super::{read_manifest, NodeFiles};
use super::{person_graph, signature};
use crate::codec::sidecar::{
    recover, vault_stats, FileStat, VaultWalk, JOURNAL_DIR, JOURNAL_INTENT, JOURNAL_PREIMAGE,
    JOURNAL_STAGED,
};
use crate::vfs::{atomic_write, read_to_vec, Vfs};

/// The module's one "the vault's current guarded stats" oracle: the
/// whole vault walked under the empty exclusion set, projected to the
/// manifest's stats shape — the fixture all three recovery tests
/// snapshot before staging their crash.
fn vault_stats_now(vfs: &dyn Vfs) -> BTreeMap<String, FileStat> {
    vault_stats(&VaultWalk::new(vfs, &NodeFiles::ALL).vault().unwrap())
}

/// The crashed-checkpoint staging the rollback tests share: the
/// journal's copy of the old Ada content under `staged_root` (the
/// staged subtree, or the journal root an older engine staged at),
/// the pre-image listing every
/// path that existed before the checkpoint began (the node files the
/// walk sees plus the on-disk views, exactly as the real [`stage`]
/// records them), and the intent naming the caller's `intent_files` —
/// a files map the disk will not match, so recovery must roll back.
fn stage_crashed_checkpoint(
    vfs: &dyn Vfs,
    staged_root: &str,
    ada_before: &[u8],
    old_stats: &BTreeMap<String, FileStat>,
    intent_files: BTreeMap<String, FileStat>,
) {
    atomic_write(vfs, &format!("{staged_root}/Person/Ada.md"), ada_before).unwrap();
    let mut preimage: Vec<String> = old_stats.keys().cloned().collect();
    preimage.extend(VaultWalk::new(vfs, &NodeFiles::ALL).view_paths().unwrap());
    preimage.sort();
    atomic_write(
        vfs,
        JOURNAL_PREIMAGE,
        &serde_json::to_vec(&preimage).unwrap(),
    )
    .unwrap();
    let intent = VaultManifest {
        files: intent_files,
        ..super::super::record::bootstrap()
    };
    atomic_write(vfs, JOURNAL_INTENT, &serde_json::to_vec(&intent).unwrap()).unwrap();
}

/// A partial checkpoint rolls back from either journal layout: the
/// staged subtree this engine writes, and the journal root an older
/// engine staged the old bytes at.
#[test]
fn journal_recovery_rolls_back_a_partial_checkpoint() {
    for staged_root in [JOURNAL_STAGED, JOURNAL_DIR] {
        rolls_back_a_partial_checkpoint_staged_at(staged_root);
    }
}

fn rolls_back_a_partial_checkpoint_staged_at(staged_root: &str) {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap();
    let store =
        crate::parse_uri_with_options(uri, None, Some(crate::codec::SnapshotCodecKind::Markdown))
            .unwrap();
    crate::checkpoint(&store, &person_graph(), None).unwrap();
    let vfs = store.vfs();
    let ada_before = read_to_vec(&*vfs, "Person/Ada.md").unwrap();

    // Simulate a crash mid-checkpoint: journal staged with the old
    // content, intent naming a new files map, one file clobbered.
    let old_stats = vault_stats_now(&*vfs);
    let mut intent_files = old_stats.clone();
    // The intent names the Ada file the crashed checkpoint *meant* to
    // write; the disk holds a half-updated "new" that matches neither
    // the intent nor the old state, so recovery must roll back.
    intent_files.insert("Person/Ada.md".to_string(), FileStat::of(b"intended"));
    stage_crashed_checkpoint(&*vfs, staged_root, &ada_before, &old_stats, intent_files);
    atomic_write(&*vfs, "Person/Ada.md", b"new").unwrap();

    recover(&store, &NodeFiles::ALL).unwrap();
    assert_eq!(
        read_to_vec(&*vfs, "Person/Ada.md").unwrap(),
        ada_before,
        "the journaled old content is restored from {staged_root}"
    );
    assert!(!vfs.exists(JOURNAL_DIR).unwrap());
    // The old manifest still governs: a plain open replays nothing.
    let (graph, _wal) = crate::open_store::<relate_executor::Graph>(&store).unwrap();
    assert_eq!(signature(&graph).0.len(), 3);
}

#[test]
fn journal_rollback_deletes_a_newly_created_view_file() {
    // A crashed checkpoint that rendered a view for a label directory
    // the pre-image never held: the view class joins the deletion
    // candidates — `intent.files` never names views (they are
    // regenerated wholesale, never guarded), so without the class walk
    // the orphaned view would survive the rollback.
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap();
    let store =
        crate::parse_uri_with_options(uri, None, Some(crate::codec::SnapshotCodecKind::Markdown))
            .unwrap();
    crate::checkpoint(&store, &person_graph(), None).unwrap();
    let vfs = store.vfs();
    let ada_before = read_to_vec(&*vfs, "Person/Ada.md").unwrap();

    // The crashed run had already written a new Place label's node
    // file and its directory view; the journal holds the old Ada
    // content, the pre-image predates the Place label, and the intent
    // names a files map the disk does not match — recovery rolls back.
    let old_stats = vault_stats_now(&*vfs);
    let mut intent_files = old_stats.clone();
    intent_files.insert("Place/Ithaca.md".to_string(), FileStat::of(b"intended"));
    stage_crashed_checkpoint(&*vfs, JOURNAL_STAGED, &ada_before, &old_stats, intent_files);
    atomic_write(
        &*vfs,
        "Place/Ithaca.md",
        b"---\ntype: Place\nname: Ithaca\n---\n",
    )
    .unwrap();
    atomic_write(&*vfs, "Place/index.md", b"# Place\n\n").unwrap();
    atomic_write(&*vfs, "Person/Ada.md", b"new").unwrap();

    recover(&store, &NodeFiles::ALL).unwrap();
    assert_eq!(
        read_to_vec(&*vfs, "Person/Ada.md").unwrap(),
        ada_before,
        "the journaled old content is restored"
    );
    assert!(
        !vfs.exists("Place/Ithaca.md").unwrap(),
        "the new node file is deleted"
    );
    assert!(
        !vfs.exists("Place/index.md").unwrap(),
        "the new view file is deleted with the label it was rendered for"
    );
    assert!(
        vfs.exists("index.md").unwrap(),
        "pre-existing views survive"
    );
    assert!(!vfs.exists(JOURNAL_DIR).unwrap());
}

#[test]
fn journal_recovery_publishes_forward_when_everything_landed() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap();
    let store =
        crate::parse_uri_with_options(uri, None, Some(crate::codec::SnapshotCodecKind::Markdown))
            .unwrap();
    crate::checkpoint(&store, &person_graph(), None).unwrap();
    let vfs = store.vfs();

    // Everything the intent names is on disk (stats match); the journal
    // only never got cleaned up. The intent is staged before the apply
    // writes its files, so it carries no mtimes.
    let stats: BTreeMap<String, FileStat> = vault_stats_now(&*vfs)
        .into_iter()
        .map(|(path, stat)| {
            (
                path,
                FileStat {
                    mtime: None,
                    ..stat
                },
            )
        })
        .collect();
    atomic_write(
        &*vfs,
        JOURNAL_INTENT,
        &serde_json::to_vec(&VaultManifest {
            checkpoint_lsn: 5,
            files: stats,
            ..super::super::record::bootstrap()
        })
        .unwrap(),
    )
    .unwrap();
    vfs.create_dir_all(JOURNAL_DIR).unwrap();

    recover(&store, &NodeFiles::ALL).unwrap();
    assert!(!vfs.exists(JOURNAL_DIR).unwrap());
    let manifest = read_manifest(&store).unwrap().unwrap();
    assert_eq!(manifest.checkpoint_lsn, 5, "the intent was published");
    // The roll-forward records the published files' mtimes, as the
    // apply would have: the next open's guard stays stat-first.
    assert!(!manifest.files.is_empty());
    assert!(
        manifest.files.values().all(|stat| stat.mtime.is_some()),
        "the rolled-forward manifest records mtimes"
    );
}

/// A crashed-checkpoint journal whose records name `key` beside the
/// store's own files — the shape a store cloned from an untrusted
/// source can carry — with `exclude` as the intent's recorded set.
fn stage_untrusted_journal(vfs: &dyn Vfs, key: &str, exclude: &[&str]) {
    let old_stats = vault_stats_now(vfs);
    let preimage: Vec<String> = old_stats.keys().cloned().collect();
    atomic_write(
        vfs,
        JOURNAL_PREIMAGE,
        &serde_json::to_vec(&preimage).unwrap(),
    )
    .unwrap();
    let mut files = old_stats;
    files.insert(key.to_string(), FileStat::of(b"intended"));
    let intent = VaultManifest {
        files,
        exclude: exclude.iter().map(|pattern| pattern.to_string()).collect(),
        ..super::super::record::bootstrap()
    };
    atomic_write(vfs, JOURNAL_INTENT, &serde_json::to_vec(&intent).unwrap()).unwrap();
}

/// A journal key escaping the store root (`../victim.txt`) is refused
/// before recovery touches it: the recovery fails naming the record and
/// the key, and the file outside the store is untouched.
#[test]
fn a_journal_key_outside_the_store_root_refuses_recovery() {
    let outer = tempfile::tempdir().unwrap();
    let victim = outer.path().join("victim.txt");
    std::fs::write(&victim, b"host file").unwrap();
    let root = outer.path().join("store");
    std::fs::create_dir_all(&root).unwrap();
    let store = crate::parse_uri_with_options(
        root.to_str().unwrap(),
        None,
        Some(crate::codec::SnapshotCodecKind::Markdown),
    )
    .unwrap();
    crate::checkpoint(&store, &person_graph(), None).unwrap();
    stage_untrusted_journal(&*store.vfs(), "../victim.txt", &[]);

    let err = recover(&store, &NodeFiles::ALL).unwrap_err().to_string();
    assert!(
        err.contains("names '../victim.txt', which is not a store path"),
        "{err}"
    );
    assert_eq!(std::fs::read(&victim).unwrap(), b"host file");
}

/// A journal key under a symlinked directory (`notes -> <outside>`,
/// excluded from the walk by the intent's own recorded set, so the
/// walk's symlink refusal never sees it) is refused before recovery
/// stats or deletes through it, and the outside file is untouched.
#[cfg(unix)]
#[test]
fn a_journal_key_under_a_symlinked_directory_refuses_recovery() {
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim.md");
    std::fs::write(&victim, b"host file").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = crate::parse_uri_with_options(
        dir.path().to_str().unwrap(),
        None,
        Some(crate::codec::SnapshotCodecKind::Markdown),
    )
    .unwrap();
    crate::checkpoint(&store, &person_graph(), None).unwrap();
    stage_untrusted_journal(&*store.vfs(), "notes/victim.md", &["notes"]);
    std::os::unix::fs::symlink(outside.path(), dir.path().join("notes")).unwrap();

    let err = recover(&store, &NodeFiles::ALL).unwrap_err().to_string();
    assert!(
        err.contains("names 'notes/victim.md', whose parent 'notes' is not a plain directory"),
        "{err}"
    );
    assert_eq!(std::fs::read(&victim).unwrap(), b"host file");
}
