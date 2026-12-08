//! Open and clone from `.rl` bundle bytes (ADR-0835): the ephemeral
//! read-only view and the durable-target clone, over the in-memory bundle
//! source.

use std::fs;
use std::path::Path;

use relate::test_opts::{count, read_only, writable};
use relate::{CloneOptions, Database, Error, OpenMode, OpenOptions};
use relate_test_support::uri;

use crate::common;
use common::store::{preview_rows, write_store_config};

/// The read-only refusal every mutating engine operation raises on the
/// bytes form — the same message a `OpenMode::ReadOnly` handle raises.
fn assert_read_only_refusal<T>(result: Result<T, relate::Error>) {
    assert!(
        matches!(&result, Err(Error::Semantic(msg))
            if msg.contains("WriteOnReadOnlyAccessDatabase")),
        "expected the read-only refusal, got: {:?}",
        result.err()
    );
}

/// Seed a directory store with one `:Seed` node, clone it into a
/// checkpointed `.rl` bundle, and return the bundle's bytes.
fn checkpointed_bundle_bytes(dir: &Path) -> Vec<u8> {
    let src = dir.join("src");
    let writer = Database::open_with(
        uri(&src),
        OpenOptions {
            snapshot_codec: Some(relate::SnapshotCodecKind::Json),
            ..writable()
        },
    )
    .unwrap();
    writer
        .connect()
        .unwrap()
        .execute("CREATE (:Seed {name: 'ada'})")
        .unwrap();
    drop(writer);
    let bundle = dir.join("backup.rl");
    Database::clone(uri(&src), uri(&bundle), CloneOptions::default()).unwrap();
    fs::read(&bundle).unwrap()
}

/// Bytes of a bundle whose WAL still holds an un-checkpointed commit: the
/// clone publishes a checkpoint, then a writable open appends one more
/// commit and drops without checkpointing (drop never checkpoints).
fn bundle_bytes_with_wal_tail(dir: &Path) -> Vec<u8> {
    checkpointed_bundle_bytes(dir);
    let bundle = dir.join("backup.rl");
    let writer = Database::open_with(uri(&bundle), writable()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Tail)").unwrap();
    drop(writer);
    fs::read(&bundle).unwrap()
}

#[test]
fn bundle_bytes_open_ephemeral_queries_and_refuses_writes() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = checkpointed_bundle_bytes(dir.path());

    let db = Database::open_bundle_bytes(&bytes, OpenOptions::default()).unwrap();
    assert!(
        db.is_read_only(),
        "the bytes open is read-only by construction"
    );
    assert_eq!(count(&db, "Seed"), 1, "the snapshot's rows are queryable");
    assert_read_only_refusal(db.connect().unwrap().execute("CREATE (:Nope)"));
    assert_read_only_refusal(db.checkpoint());
}

#[test]
fn bundle_bytes_open_replays_the_in_bundle_wal() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = bundle_bytes_with_wal_tail(dir.path());

    let db = Database::open_bundle_bytes(&bytes, OpenOptions::default()).unwrap();
    assert_eq!(count(&db, "Seed"), 1, "the checkpointed cut loads");
    assert_eq!(count(&db, "Tail"), 1, "the un-checkpointed commit replays");
}

#[test]
fn bundle_bytes_open_ignores_a_requested_writable_mode() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = checkpointed_bundle_bytes(dir.path());

    // `opts.mode` is not consulted: even an explicit `Writable` (the
    // default) opens the read-only ephemeral view.
    let db = Database::open_bundle_bytes(
        &bytes,
        OpenOptions {
            mode: OpenMode::Writable,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    assert!(db.is_read_only());
    assert_read_only_refusal(db.connect().unwrap().execute("CREATE (:Nope)"));
}

#[test]
fn bundle_bytes_open_resolves_the_carried_config_in_band() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let writer = Database::open_with(uri(&src), writable()).unwrap();
    writer.connect().unwrap().execute("CREATE ()").unwrap();
    drop(writer);
    write_store_config(&src, "version: 1\npreview:\n  - ontology\n");
    let bundle = dir.path().join("backup.rl");
    Database::clone(uri(&src), uri(&bundle), CloneOptions::default()).unwrap();
    let bytes = fs::read(&bundle).unwrap();

    let db = Database::open_bundle_bytes(&bytes, OpenOptions::default()).unwrap();
    assert_eq!(
        preview_rows(&db),
        ["relate.preview.ontology"],
        "the carried client contract resolves from the bytes alone"
    );
}

#[test]
fn bundle_bytes_open_refuses_malformed_bytes() {
    let err = Database::open_bundle_bytes(b"not a bundle", OpenOptions::default())
        .err()
        .unwrap();
    assert!(
        matches!(&err, Error::Storage(msg) if msg.contains("not a Relate .rl bundle")),
        "{err}"
    );
    let err = Database::open_bundle_bytes(b"", OpenOptions::default())
        .err()
        .unwrap();
    assert!(
        matches!(&err, Error::Storage(msg)
            if msg.contains("read-only open requires an existing database")),
        "{err}"
    );
    let dir = tempfile::tempdir().unwrap();
    let truncated = &checkpointed_bundle_bytes(dir.path())[..500];
    let err = Database::open_bundle_bytes(truncated, OpenOptions::default())
        .err()
        .unwrap();
    assert!(
        matches!(&err, Error::Storage(msg) if msg.contains("truncated .rl superblock")),
        "{err}"
    );
}

#[test]
fn bundle_bytes_open_refuses_a_wal_dir() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = checkpointed_bundle_bytes(dir.path());
    let err = Database::open_bundle_bytes(
        &bytes,
        OpenOptions {
            wal_dir: Some(dir.path().join("wal").to_path_buf()),
            ..OpenOptions::default()
        },
    )
    .err()
    .unwrap();
    assert!(
        matches!(&err, Error::Storage(msg)
            if msg.contains("wal_dir is not supported for .rl single-file databases")),
        "{err}"
    );
}

#[test]
fn bundle_bytes_clone_creates_a_writable_store() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = bundle_bytes_with_wal_tail(dir.path());

    let dest = dir.path().join("clone");
    Database::clone_from_bytes(&bytes, uri(&dest), CloneOptions::default()).unwrap();
    let clone = Database::open_with(uri(&dest), writable()).unwrap();
    assert_eq!(count(&clone, "Seed"), 1);
    assert_eq!(
        count(&clone, "Tail"),
        1,
        "the replayed tail is published too"
    );
    clone.connect().unwrap().execute("CREATE (:Grown)").unwrap();
    drop(clone);
    let reopened = Database::open_with(uri(&dest), read_only()).unwrap();
    assert_eq!(
        count(&reopened, "Grown"),
        1,
        "the clone is a writable store"
    );
}

#[test]
fn bundle_bytes_clone_keeps_the_source_codec_into_both_destinations() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = checkpointed_bundle_bytes(dir.path());

    // The seeded source is JSON; the default-keep clone stays JSON in both
    // destination forms (ADR-0163's kept-codec default over a bytes source).
    let kept_dir = dir.path().join("kept");
    Database::clone_from_bytes(&bytes, uri(&kept_dir), CloneOptions::default()).unwrap();
    assert!(
        kept_dir.join("graph.json").exists(),
        "the directory keeps json"
    );
    let kept_bundle = dir.path().join("kept.rl");
    Database::clone_from_bytes(&bytes, uri(&kept_bundle), CloneOptions::default()).unwrap();
    let reopened = Database::open_with(uri(&kept_bundle), read_only()).unwrap();
    assert_eq!(count(&reopened, "Seed"), 1, "the .rl clone opens");
}

#[test]
fn bundle_bytes_clone_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = checkpointed_bundle_bytes(dir.path());

    let existing = dir.path().join("existing");
    fs::write(&existing, b"taken").unwrap();
    let err =
        Database::clone_from_bytes(&bytes, uri(&existing), CloneOptions::default()).unwrap_err();
    assert!(
        matches!(&err, Error::Storage(msg) if msg.contains("destination already exists")),
        "{err}"
    );
    assert_eq!(
        fs::read(&existing).unwrap(),
        b"taken",
        "refused, not adopted"
    );

    let err = Database::clone_from_bytes(&bytes, ":memory:", CloneOptions::default()).unwrap_err();
    assert!(
        matches!(&err, Error::Storage(msg) if msg.contains("clone destination must be")),
        "{err}"
    );

    let err = Database::clone_from_bytes(
        &bytes,
        uri(&dir.path().join("wal-dest")),
        CloneOptions {
            wal_dir: Some(dir.path().join("wal").to_path_buf()),
            ..CloneOptions::default()
        },
    )
    .unwrap_err();
    assert!(
        matches!(&err, Error::Storage(msg)
            if msg.contains("wal_dir is not supported for .rl single-file databases")),
        "{err}"
    );
    assert!(!dir.path().join("wal-dest").exists());
}

#[test]
fn bundle_bytes_clone_refuses_malformed_bytes_without_creating_a_destination() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("dest");
    let err = Database::clone_from_bytes(b"not a bundle", uri(&dest), CloneOptions::default())
        .unwrap_err();
    assert!(
        matches!(&err, Error::Storage(msg) if msg.contains("not a Relate .rl bundle")),
        "{err}"
    );
    assert!(
        !dest.exists(),
        "a refused source never creates the destination"
    );
}
