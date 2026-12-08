//! The in-memory bytes form of a read-only bundle open (ADR-0835).
use super::super::io::BYTES_BACKING_READ_ONLY;
use super::super::*;
use super::host_bytes;

/// Seed a host bundle carrying one multi-page file plus a second file, and
/// return its bytes.
fn seeded_bytes() -> (tempfile::TempDir, std::path::PathBuf, Box<[u8]>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seeded.rl");
    let vfs = BundleVfs::open_or_create(&path).unwrap();
    let mut big = vfs.open("data/big", VfsOpen::create_truncate()).unwrap();
    big.write_all(&vec![b'a'; PAGE * 3 + 17]).unwrap();
    big.sync_all().unwrap();
    drop(big);
    let mut small = vfs.open("note.txt", VfsOpen::create_truncate()).unwrap();
    small.write_all(b"note bytes").unwrap();
    small.sync_all().unwrap();
    drop((small, vfs));
    let bytes = std::fs::read(&path).unwrap().into_boxed_slice();
    (dir, path, bytes)
}

#[test]
fn bytes_open_reads_what_the_host_open_reads() {
    let (_dir, path, bytes) = seeded_bytes();
    let from_bytes = BundleVfs::open_read_only_bytes(bytes).unwrap();
    let from_host = BundleVfs::open_read_only(&path).unwrap();
    assert_eq!(
        from_bytes.list_dir("").unwrap(),
        from_host.list_dir("").unwrap()
    );
    assert_eq!(
        from_bytes.list_dir("data").unwrap(),
        from_host.list_dir("data").unwrap()
    );
    for name in ["data/big", "note.txt", "missing"] {
        assert_eq!(
            from_bytes.exists(name).unwrap(),
            from_host.exists(name).unwrap()
        );
    }
    for name in ["data/big", "note.txt"] {
        assert_eq!(
            from_bytes.metadata(name).unwrap().len,
            from_host.metadata(name).unwrap().len
        );
    }
    for vfs in [&from_bytes, &from_host] {
        let mut file = vfs.open("data/big", VfsOpen::read_only()).unwrap();
        let mut tail = vec![0u8; 17];
        file.seek(SeekFrom::Start((PAGE * 3) as u64)).unwrap();
        file.read_exact(&mut tail).unwrap();
        assert!(tail.iter().all(|&b| b == b'a'));
        let mut note = vec![0u8; 10];
        vfs.open("note.txt", VfsOpen::read_only())
            .unwrap()
            .read_exact(&mut note)
            .unwrap();
        assert_eq!(note, b"note bytes");
    }
}

#[test]
fn bytes_open_is_backed_by_bytes_and_a_host_open_by_a_host_file() {
    let (_dir, path, bytes) = seeded_bytes();
    // The backing variant is the one host-vs-bytes discriminator; there is
    // no path to carry and none to report.
    assert!(matches!(
        BundleVfs::open_read_only_bytes(bytes).unwrap().lock().io,
        BundleIo::Bytes(_)
    ));
    assert!(matches!(
        BundleVfs::open_read_only(&path).unwrap().lock().io,
        BundleIo::Host(_)
    ));
}

#[test]
fn bytes_open_refuses_empty_and_non_bundle_bytes() {
    let err = BundleVfs::open_read_only_bytes(vec![].into_boxed_slice())
        .err()
        .unwrap();
    assert!(
        err.to_string()
            .contains("read-only open requires an existing database"),
        "{err}"
    );
    let err = BundleVfs::open_read_only_bytes(b"not a bundle".to_vec().into_boxed_slice())
        .err()
        .unwrap();
    assert!(err.to_string().contains("MDBCLB01"), "{err}");
    let err = BundleVfs::open_read_only_bytes(MAGIC.to_vec().into_boxed_slice())
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("truncated .rl superblock"),
        "{err}"
    );
}

#[test]
fn bytes_open_is_read_only_by_construction() {
    let (_dir, _path, bytes) = seeded_bytes();
    let vfs = BundleVfs::open_read_only_bytes(bytes).unwrap();
    fn refused<T>(result: Result<T>) {
        let err = result.err().unwrap();
        assert!(err.to_string().contains(BYTES_BACKING_READ_ONLY), "{err}");
    }
    // The tree as the handle that owns the backing sees it, before the
    // refusals and after them.
    let tree_before = vfs.list_dir("").unwrap();
    let note_before = super::super::super::read_to_vec(&vfs, "note.txt").unwrap();
    refused(vfs.open("data/big", VfsOpen::create_truncate()));
    refused(vfs.open("fresh", VfsOpen::read_write()));
    refused(vfs.remove_file("note.txt"));
    refused(vfs.remove_dir_all("data"));
    refused(vfs.rename("note.txt", "renamed.txt"));
    let mut file = vfs.open("note.txt", VfsOpen::read_only()).unwrap();
    refused(file.write_all(b"x"));
    refused(file.set_len(4));
    drop(file);
    // Refused mutations leave the backing's tree unchanged, observed
    // through the same handle that refused them.
    assert_eq!(vfs.list_dir("").unwrap(), tree_before);
    assert_eq!(
        super::super::super::read_to_vec(&vfs, "note.txt").unwrap(),
        note_before
    );
}

#[test]
fn bytes_open_never_touches_a_host_file() {
    let (dir, path, bytes) = seeded_bytes();
    let before = host_bytes(&BundleVfs::open_read_only(&path).unwrap());
    let vfs = BundleVfs::open_read_only_bytes(bytes).unwrap();
    assert!(vfs.open("note.txt", VfsOpen::read_only()).is_ok());
    assert!(vfs.sync_dir("").is_ok());
    drop(vfs);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
