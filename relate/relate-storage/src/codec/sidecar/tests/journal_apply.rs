use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::spy::{SpyEvent, SpyLog, SpyVault, SpyVfs};
use crate::codec::folder::FolderFiles;
use crate::codec::sidecar::*;
use crate::codec::SnapshotCodecKind;
use crate::vfs::{atomic_write, MemoryVfs, Vfs};
use crate::{OpenMode, StoreTarget};

#[test]
fn apply_journaled_delta_stages_on_demand_and_preserves_commit_point_sync_all() {
    let fx = SpyVault::three_persons();
    let class = fx.class();
    let census = stat_first_census(&fx.target, &class).unwrap();
    let mut preimage_paths: BTreeSet<String> =
        census.paths.iter().map(|p| p.path.clone()).collect();
    preimage_paths.extend(census.views.iter().cloned());

    let existing_index = crate::vfs::read_to_vec(&*fx.spy, "index.md").unwrap();
    let mut manifest = census.previous.unwrap();
    let ada_new = b"---\ntype: Person\nname: Ada-updated\n---\n".to_vec();
    let mary_new = b"---\ntype: Person\nname: Mary\n---\n".to_vec();
    manifest.files.remove("Person/Lin.md");
    manifest
        .files
        .insert("Person/Ada.md".to_string(), FileStat::of(&ada_new));
    manifest
        .files
        .insert("Person/Mary.md".to_string(), FileStat::of(&mary_new));

    let intents = vec![
        DeltaIntent::Write("Person/Ada.md", ada_new.as_slice()),
        DeltaIntent::Write("Person/Mary.md", mary_new.as_slice()),
        DeltaIntent::Write("index.md", existing_index.as_slice()),
        DeltaIntent::Delete("Person/Lin.md"),
    ];
    fx.spy.take();

    let published = apply_journaled_delta(
        &fx.target,
        &class,
        &fx.graph,
        ApplyDelta {
            preimage_paths: &preimage_paths,
            intents: &intents,
        },
        manifest,
    )
    .unwrap();
    let log = fx.spy.take();

    assert!(
        !log.read_opens().contains(&"Person/Grace.md"),
        "untouched file must not be read: {:?}",
        log.read_opens()
    );
    assert!(
        !log.read_opens().contains(&"Person/Mary.md"),
        "brand-new file must not be read: {:?}",
        log.read_opens()
    );
    assert!(
        !log.renames()
            .iter()
            .any(|(_, to)| *to == "index.md" || *to == format!("{JOURNAL_STAGED}/index.md")),
        "unchanged view must skip both staging and writing: {:?}",
        log.renames()
    );
    assert!(
        log.renames()
            .iter()
            .any(|(_, to)| *to == format!("{JOURNAL_STAGED}/Person/Ada.md")),
        "modified file staged: {:?}",
        log.renames()
    );
    assert!(
        log.renames()
            .iter()
            .any(|(_, to)| *to == format!("{JOURNAL_STAGED}/Person/Lin.md")),
        "deleted file staged: {:?}",
        log.renames()
    );
    assert_eq!(
        log.remove_batches(),
        vec![&["Person/Lin.md".to_string()][..]]
    );
    assert!(
        log.sync_alls()
            .iter()
            .any(|p| p.starts_with(JOURNAL_INTENT)),
        "JOURNAL_INTENT must use sync_all: {:?}",
        log.sync_alls()
    );
    assert!(
        log.sync_alls().iter().any(|p| p.starts_with(MANIFEST)),
        "MANIFEST must use sync_all: {:?}",
        log.sync_alls()
    );
    assert!(
        !log.sync_alls()
            .iter()
            .any(|p| p.starts_with("Person/") || p.starts_with(JOURNAL_STAGED)),
        "bulk files must use durability_barrier, not sync_all: {:?}",
        log.sync_alls()
    );
    assert!(
        log.barriers()
            .iter()
            .any(|p| p.starts_with("Person/Ada.md")),
        "applied files must use durability_barrier: {:?}",
        log.barriers()
    );
    assert_eq!(
        log.metadata(),
        vec!["Person/Ada.md", "Person/Mary.md"],
        "only written guarded files should be re-statted"
    );
    assert!(published.files["Person/Ada.md"].mtime.is_some());
    assert!(published.files["Person/Mary.md"].mtime.is_some());
    assert!(published.files["Person/Grace.md"].mtime.is_some());
    assert_eq!(
        crate::vfs::read_to_vec(&*fx.spy, "Person/Ada.md").unwrap(),
        ada_new
    );
    assert_eq!(
        crate::vfs::read_to_vec(&*fx.spy, "Person/Mary.md").unwrap(),
        mary_new
    );
    assert!(!fx.spy.inner.exists("Person/Lin.md").unwrap());
}

#[test]
fn apply_journaled_delta_skips_staging_unchanged_views() {
    let fx = SpyVault::three_persons();
    let class = fx.class();
    let census = stat_first_census(&fx.target, &class).unwrap();
    let mut preimage_paths: BTreeSet<String> =
        census.paths.iter().map(|p| p.path.clone()).collect();
    preimage_paths.extend(census.views.iter().cloned());
    let mut view_bytes = Vec::new();
    for view in &census.views {
        view_bytes.push((
            view.as_str(),
            crate::vfs::read_to_vec(&*fx.spy, view).unwrap(),
        ));
    }
    let ada_new = b"---\ntype: Person\nname: Ada-v2\n---\n".to_vec();
    let mut intents: Vec<DeltaIntent<'_>> = view_bytes
        .iter()
        .map(|(view, bytes)| DeltaIntent::Write(view, bytes.as_slice()))
        .collect();
    intents.push(DeltaIntent::Write("Person/Ada.md", ada_new.as_slice()));
    let mut manifest = census.previous.unwrap();
    manifest
        .files
        .insert("Person/Ada.md".to_string(), FileStat::of(&ada_new));
    fx.spy.take();

    apply_journaled_delta(
        &fx.target,
        &class,
        &fx.graph,
        ApplyDelta {
            preimage_paths: &preimage_paths,
            intents: &intents,
        },
        manifest,
    )
    .unwrap();
    let log = fx.spy.take();
    for view in ["index.md", "Person/index.md", "log.md"] {
        assert!(
            !log.renames()
                .iter()
                .any(|(_, to)| *to == format!("{JOURNAL_STAGED}/{view}")),
            "unchanged view {view} must not be staged: {:?}",
            log.renames()
        );
    }
    assert!(
        log.renames()
            .iter()
            .any(|(_, to)| *to == format!("{JOURNAL_STAGED}/Person/Ada.md")),
        "modified file must be staged: {:?}",
        log.renames()
    );
    assert!(log
        .sync_alls()
        .iter()
        .any(|p| p.starts_with(JOURNAL_INTENT)));
    assert!(log.sync_alls().iter().any(|p| p.starts_with(MANIFEST)));
    assert!(!log
        .sync_alls()
        .iter()
        .any(|p| p.starts_with("Person/") || p.starts_with(JOURNAL_STAGED)));
}

#[test]
fn apply_journaled_delta_refuses_delete_outside_preimage_and_duplicate_intents() {
    let fx = SpyVault::three_persons();
    let class = fx.class();
    let census = stat_first_census(&fx.target, &class).unwrap();
    let mut preimage_paths: BTreeSet<String> =
        census.paths.iter().map(|p| p.path.clone()).collect();
    preimage_paths.extend(census.views.iter().cloned());
    let manifest = census.previous.unwrap();
    fx.spy.take();

    let missing_delete = [DeltaIntent::Delete("Person/Missing.md")];
    let err = apply_journaled_delta(
        &fx.target,
        &class,
        &fx.graph,
        ApplyDelta {
            preimage_paths: &preimage_paths,
            intents: &missing_delete,
        },
        manifest.clone(),
    )
    .expect_err("delete outside preimage_paths must refuse");
    assert!(
        err.to_string().contains("not in the checkpoint pre-image"),
        "{err}"
    );
    let log = fx.spy.take();
    assert!(log.renames().is_empty());
    assert!(log.remove_batches().is_empty());

    let duplicate = [
        DeltaIntent::Write("Person/Ada.md", b"---\nname: Ada\n---\n"),
        DeltaIntent::Delete("Person/Ada.md"),
    ];
    let err = apply_journaled_delta(
        &fx.target,
        &class,
        &fx.graph,
        ApplyDelta {
            preimage_paths: &preimage_paths,
            intents: &duplicate,
        },
        manifest,
    )
    .expect_err("duplicate intent path must refuse");
    assert!(err.to_string().contains("more than once"), "{err}");
    let log = fx.spy.take();
    assert!(log.renames().is_empty());
    assert!(log.remove_batches().is_empty());
}

fn stage_journal(vfs: &dyn Vfs, preimage: &[&str], intent: &SidecarManifest) {
    atomic_write(
        vfs,
        JOURNAL_PREIMAGE,
        &serde_json::to_vec(preimage).unwrap(),
    )
    .unwrap();
    atomic_write(vfs, JOURNAL_INTENT, &serde_json::to_vec(intent).unwrap()).unwrap();
}

fn synced_before_manifest_publish(log: &SpyLog) -> BTreeSet<&str> {
    let manifest_pos = log
        .events
        .iter()
        .position(|e| matches!(e, SpyEvent::Rename { to, .. } if to == MANIFEST))
        .expect("roll-forward must publish manifest");
    log.events[..manifest_pos]
        .iter()
        .filter_map(|e| match e {
            SpyEvent::SyncDir(dir) => Some(dir.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn journal_recover_roll_forward_syncs_intent_parents_before_manifest() {
    let fx = SpyVault::three_persons();
    let mut manifest = read_manifest(&fx.target, &fx.class()).unwrap().unwrap();
    let root_bytes = b"---\nname: Root\n---\n";
    let nested_bytes = b"---\nname: Nested\n---\n";
    atomic_write(&*fx.spy, "Root.md", root_bytes).unwrap();
    atomic_write(&*fx.spy, "Team/sub/Nested.md", nested_bytes).unwrap();
    manifest.checkpoint_lsn += 1;
    manifest.files.insert(
        "Root.md".to_string(),
        FileStat {
            mtime: None,
            ..FileStat::of(root_bytes)
        },
    );
    manifest.files.insert(
        "Team/sub/Nested.md".to_string(),
        FileStat {
            mtime: None,
            ..FileStat::of(nested_bytes)
        },
    );
    let preimage = ["Person/Ada.md", "Person/Grace.md", "Person/Lin.md"];
    stage_journal(&*fx.spy, &preimage, &manifest);
    let class = fx.class();
    fx.spy.take();

    recover(&fx.target, &class).unwrap();
    let log = fx.spy.take();

    assert!(!fx.spy.inner.exists(JOURNAL_DIR).unwrap());
    let published = read_manifest(&fx.target, &class).unwrap().unwrap();
    assert_eq!(published.checkpoint_lsn, manifest.checkpoint_lsn);
    let synced_before_manifest = synced_before_manifest_publish(&log);
    for expected in ["", "Person", "Team", "Team/sub"] {
        assert!(
            synced_before_manifest.contains(expected),
            "intent ancestor '{expected}' must sync before manifest: {:?}",
            log.events
        );
    }
}

#[test]
fn journal_recover_roll_forward_syncs_surviving_preimage_ancestors_after_delete() {
    let fx = SpyVault::three_persons();
    let class = fx.class();
    let mut manifest = read_manifest(&fx.target, &class).unwrap().unwrap();
    fx.spy.create_dir_all("Archive").unwrap();
    fx.spy.create_dir_all("EmptyDir").unwrap();
    fx.spy.remove_file("Person/Lin.md").unwrap();
    manifest.checkpoint_lsn += 1;
    manifest.files.remove("Person/Lin.md");
    let preimage = [
        "Archive/sub/Old.md",
        "EmptyDir/Gone.md",
        "Person/Ada.md",
        "Person/Grace.md",
        "Person/Lin.md",
        "Solo/Gone.md",
    ];
    stage_journal(&*fx.spy, &preimage, &manifest);
    fx.spy.take();

    recover(&fx.target, &class).unwrap();
    let log = fx.spy.take();

    assert!(!fx.spy.inner.exists(JOURNAL_DIR).unwrap());
    let synced_before_manifest = synced_before_manifest_publish(&log);
    for expected in ["", "Archive", "EmptyDir", "Person"] {
        assert!(
            synced_before_manifest.contains(expected),
            "surviving ancestor '{expected}' must sync before manifest: {:?}",
            log.events
        );
    }
    #[cfg(unix)]
    {
        assert!(
            !synced_before_manifest.contains("Archive/sub"),
            "pruned dir must not fail or log sync: {:?}",
            log.events
        );
        assert!(
            !synced_before_manifest.contains("Solo"),
            "pruned dir must not fail or log sync: {:?}",
            log.events
        );
    }
}

#[test]
fn journal_recover_roll_forward_syncs_deleted_parent_on_memory_vfs() {
    let mem: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    let spy = SpyVfs::new(mem);
    let target = StoreTarget::from_vfs_with_codec_opening(
        Arc::clone(&spy) as Arc<dyn Vfs>,
        SnapshotCodecKind::Markdown,
        OpenMode::OpenOrCreate,
        None,
    )
    .unwrap();
    let class = FolderFiles::of_store(&target);
    let mut intent = SidecarManifest::bootstrap(SidecarCodec::Markdown);
    intent.checkpoint_lsn = 2;
    intent.files = BTreeMap::new();
    stage_journal(&*spy, &["RemovedDir/Only.md"], &intent);
    spy.take();

    recover(&target, &class).unwrap();
    let log = spy.take();

    let synced_before_manifest = synced_before_manifest_publish(&log);
    assert!(
        synced_before_manifest.contains("RemovedDir"),
        "deleted file parent must sync on MemoryVfs before manifest: {:?}",
        log.events
    );
    assert!(
        synced_before_manifest.contains(""),
        "root must sync before manifest: {:?}",
        log.events
    );
}

#[test]
fn journal_recover_fast_clear_syncs_engine_dir_before_removing_journal() {
    let fx = SpyVault::three_persons();
    let class = fx.class();
    let published = read_manifest(&fx.target, &class).unwrap().unwrap();
    let preimage: Vec<String> = published.files.keys().cloned().collect();
    let preimage_refs: Vec<&str> = preimage.iter().map(String::as_str).collect();
    stage_journal(&*fx.spy, &preimage_refs, &published);
    fx.spy.take();

    recover(&fx.target, &class).unwrap();
    let log = fx.spy.take();

    assert!(!fx.spy.inner.exists(JOURNAL_DIR).unwrap());
    assert!(
        !log.renames().iter().any(|(_, to)| *to == MANIFEST),
        "fast-clear must not rewrite manifest: {:?}",
        log.events
    );
    let remove_pos = log
        .events
        .iter()
        .position(|e| *e == SpyEvent::RemoveDirAll(JOURNAL_DIR.to_string()))
        .expect("fast-clear must remove journal");
    assert!(
        log.events[..remove_pos]
            .iter()
            .any(|e| *e == SpyEvent::SyncDir(ENGINE_DIR.to_string())),
        "ENGINE_DIR must sync before journal removal: {:?}",
        log.events
    );
    assert!(
        log.events[remove_pos + 1..]
            .iter()
            .any(|e| *e == SpyEvent::SyncDir(ENGINE_DIR.to_string())),
        "ENGINE_DIR must sync after journal removal: {:?}",
        log.events
    );
}
