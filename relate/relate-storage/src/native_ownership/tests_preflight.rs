//! Preflight refusal wording pins — a sibling of the reset arcs, keeping
//! `tests.rs` under the no-1k-line rule (LABS-311). Shares its imports
//! through `use super::*`; platform-neutral, so both OS families run it.

use super::*;

fn ordinary_root_check() -> RoleCheck {
    RoleCheck::Root {
        reset: false,
        direct_wal: false,
        newly_created: false,
        root_shape: RootShape::Ordinary,
    }
}

#[test]
fn preflight_names_a_non_store_directory_instead_of_a_migration() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("notes");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("notes.txt"), b"hello").unwrap();
    let message = preflight_role(&root, ordinary_root_check())
        .unwrap_err()
        .to_string();
    assert!(message.contains("is not a relate store"), "{message}");
    assert!(!message.contains("migration"), "{message}");
}

#[test]
fn preflight_keeps_the_migration_wording_for_a_reset_of_an_unevidenced_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("notes");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("notes.txt"), b"hello").unwrap();
    let message = preflight_role(&root, RoleCheck::reset_ordinary_root())
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("explicit offline migration required"),
        "{message}"
    );
}

#[test]
fn preflight_keeps_the_migration_wording_for_a_root_with_a_wal_child() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("legacy");
    fs::create_dir_all(root.join("wal")).unwrap();
    fs::write(root.join("notes.txt"), b"hello").unwrap();
    let message = preflight_role(&root, ordinary_root_check())
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("explicit offline migration required"),
        "{message}"
    );
}
