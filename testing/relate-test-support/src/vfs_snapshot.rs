use std::collections::BTreeMap;
use std::sync::Arc;

use relate_storage::{atomic_write, read_to_vec, MemoryVfs, SnapshotCodecKind, Vfs};

use crate::vfs_walk::walk_vfs;

const ENGINE_DIR: &str = match SnapshotCodecKind::Folder.engine_dir() {
    Some(dir) => dir,
    None => panic!("folder stores carry an engine directory"),
};

/// Whether `path` sits at or beneath the folder store's hidden engine sidecar directory.
pub fn is_engine_path(path: &str) -> bool {
    path == ENGINE_DIR
        || path
            .strip_prefix(ENGINE_DIR)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Copies every file in `src` into a fresh [`MemoryVfs`].
pub fn clone_vfs(src: &dyn Vfs) -> Arc<MemoryVfs> {
    let dst = Arc::new(MemoryVfs::new());
    for path in walk_vfs(src, "") {
        let bytes = read_to_vec(src, &path).expect("read source vfs file");
        atomic_write(&*dst, &path, &bytes).expect("clone file into target vfs");
    }
    dst
}

/// Captures every non-engine data file in `vfs` as a sorted path-to-bytes map.
pub fn snapshot_data_files(vfs: &dyn Vfs) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for path in walk_vfs(vfs, "") {
        if !is_engine_path(&path) {
            let bytes = read_to_vec(vfs, &path).expect("read data file");
            files.insert(path, bytes);
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_engine_path_matches_sidecar_dir_and_descendants_only() {
        assert!(is_engine_path(ENGINE_DIR));
        assert!(is_engine_path(&format!("{ENGINE_DIR}/manifest.json")));
        assert!(!is_engine_path(&format!("{ENGINE_DIR}-other/file.txt")));
        assert!(!is_engine_path("notes/a.md"));
    }

    #[test]
    fn clone_and_snapshot_copy_all_and_filter_engine_files() {
        let src = MemoryVfs::new();
        atomic_write(&src, "a.md", b"alpha").unwrap();
        atomic_write(&src, "nested/b.md", b"beta").unwrap();
        atomic_write(&src, &format!("{ENGINE_DIR}/manifest.json"), b"{}").unwrap();

        let cloned = clone_vfs(&src);
        assert_eq!(
            read_to_vec(&*cloned, &format!("{ENGINE_DIR}/manifest.json")).unwrap(),
            b"{}"
        );
        assert_eq!(
            snapshot_data_files(&*cloned),
            BTreeMap::from([
                ("a.md".to_string(), b"alpha".to_vec()),
                ("nested/b.md".to_string(), b"beta".to_vec()),
            ])
        );
    }
}
