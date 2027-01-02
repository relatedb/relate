//! The open-path tests: the constructor family's trim and repair
//! behavior (torn tails on the active and closed segments, the notify
//! callback, the read-only open's tolerance of a short highest segment).
//! Split from the root test module so neither file creeps past the 1k-line
//! boundary; the shared frame-writing helpers stay there and arrive
//! through the glob.

use super::*;

/// A torn frame suffix on `path`: a plausible-length header (crc, then a
/// length the file never completes) plus a truncated body — the byte shape
/// a crash mid-append or a relaxed rotate leaves behind. Both torn-tail
/// tests spell it through this one fn.
fn append_torn_frame(path: &std::path::Path) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(&123u32.to_le_bytes()).unwrap();
    file.write_all(&100u32.to_le_bytes()).unwrap();
    file.write_all(b"{\"").unwrap();
}

#[test]
fn wal_open_notifying_hands_each_trim_to_the_callback() {
    let vfs = Arc::new(MemoryVfs::new());
    write_magic(&*vfs, "00000001.log", MAGIC).unwrap();
    vfs.open("00000001.log", VfsOpen::append_create())
        .unwrap()
        .write_all(&[1, 2])
        .unwrap();
    write_magic(&*vfs, "00000002.log", MAGIC).unwrap();

    let mut seen = Vec::new();
    let (_wal, trimmed_tails) = Wal::open_notifying(
        Arc::clone(&vfs) as Arc<dyn Vfs>,
        "",
        0,
        Error::WAL_PAYLOAD_CAP_BYTES,
        &mut |tail| seen.push(tail.clone()),
    )
    .unwrap();
    assert_eq!(
        seen,
        vec![TrimmedTail {
            path: "00000001.log".to_string(),
            discarded_bytes: 2,
        }]
    );
    assert_eq!(seen, trimmed_tails, "the callback saw the returned trims");
}

#[test]
fn wal_torn_closed_tail_is_trimmed_to_the_committed_prefix() {
    // A relaxed (snapshot) rotate skips the barrier, so a torn suffix can land
    // on a just-rotated *closed* segment. Recovery keeps the intact prefix and
    // trims the torn 2-byte suffix instead of failing closed.
    let vfs = Arc::new(MemoryVfs::new());
    write_magic(&*vfs, "00000001.log", MAGIC).unwrap();
    vfs.open("00000001.log", VfsOpen::append_create())
        .unwrap()
        .write_all(&[1, 2])
        .unwrap();
    write_magic(&*vfs, "00000002.log", MAGIC).unwrap();

    let (wal, trimmed_tails) = Wal::open_with_report(
        Arc::clone(&vfs) as Arc<dyn Vfs>,
        "",
        0,
        Error::WAL_PAYLOAD_CAP_BYTES,
    )
    .unwrap();
    assert!(wal.replay(0).unwrap().is_empty());
    assert_eq!(
        vfs.metadata("00000001.log").unwrap().len,
        MAGIC.len() as u64,
        "closed torn suffix must be trimmed to the committed prefix"
    );
    assert_eq!(
        trimmed_tails,
        vec![TrimmedTail {
            path: "00000001.log".to_string(),
            discarded_bytes: 2,
        }],
        "a trimmed torn tail is reported by the open, not repaired silently"
    );
}

#[test]
fn wal_in_range_truncated_closed_payload_trims_suffix_and_preserves_prefix() {
    let vfs = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    append_n(&mut wal, 2);
    wal.rotate().unwrap();
    let path = "wal/00000001.log";
    let committed = crate::vfs::read_to_vec(&*vfs, path).unwrap();

    // A complete in-range header whose declared payload runs past physical EOF
    // in a *closed* segment is a torn suffix (relaxed rotate), not bitrot.
    write_header(&*vfs, path, 64); // Within the cap, beyond the closed file's end.
    vfs.open(path, VfsOpen::append_create())
        .unwrap()
        .write_all(b"partial")
        .unwrap();
    let corrupted = crate::vfs::read_to_vec(&*vfs, path).unwrap();
    assert!(corrupted.len() > committed.len());

    // The existing handle neither errors nor treats the torn suffix as a
    // commit: replay and a bounded record read both return the intact committed prefix.
    assert_eq!(
        wal.replay(0)
            .unwrap()
            .iter()
            .map(|r| r.lsn)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(
        wal.records_after(0, 2)
            .unwrap()
            .iter()
            .map(|r| r.lsn)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    drop(wal);

    // Reopen succeeds and atomically trims the damaged suffix back to the
    // committed prefix; the intact records still replay.
    let recovered = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    assert_eq!(
        recovered
            .replay(0)
            .unwrap()
            .iter()
            .map(|r| r.lsn)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(crate::vfs::read_to_vec(&*vfs, path).unwrap(), committed);
}

#[test]
fn wal_repairs_incomplete_active_tail_before_append_on_native_and_memory() {
    fn check(vfs: Arc<dyn Vfs>) {
        let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
        append_n(&mut wal, 2);
        drop(wal);
        let path = "wal/00000001.log";
        write_header(&*vfs, path, 12);
        vfs.open(path, VfsOpen::append_create())
            .unwrap()
            .write_all(b"{")
            .unwrap();
        let mut reopened = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
        assert_eq!(reopened.replay(0).unwrap().len(), 2);
        assert_eq!(reopened.append_commit(3, &[]).unwrap(), 3);
        assert_eq!(
            reopened
                .replay(0)
                .unwrap()
                .iter()
                .map(|r| r.lsn)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(reopened.records_after(0, 10).unwrap().len(), 3);
        drop(reopened);
        assert_eq!(
            Wal::open(vfs, "wal", 0).unwrap().replay(0).unwrap().len(),
            3
        );
    }
    check(Arc::new(MemoryVfs::new()));
    let dir = tempfile::tempdir().unwrap();
    check(Arc::new(NativeVfs::new(dir.path())));
}

/// ADR-0098: the shared atomic writer must never follow a pre-existing
/// temp-path symlink.
#[cfg(unix)]
#[test]
fn wal_repair_does_not_overwrite_temp_symlink_target() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let vfs = Arc::new(NativeVfs::new(dir.path()));
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    append_n(&mut wal, 2);
    drop(wal);
    let path = "wal/00000001.log";
    write_header(&*vfs, path, 12);
    vfs.open(path, VfsOpen::append_create())
        .unwrap()
        .write_all(b"{")
        .unwrap();
    let sentinel = dir.path().join("sentinel");
    std::fs::write(&sentinel, b"do not truncate me").unwrap();
    let tmp = dir.path().join("wal/00000001.log.tmp");
    symlink(&sentinel, &tmp).unwrap();

    let mut repaired = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"do not truncate me");
    assert_eq!(std::fs::read_link(&tmp).unwrap(), sentinel);
    assert_eq!(repaired.replay(0).unwrap().len(), 2);
    assert_eq!(repaired.append_commit(3, &[]).unwrap(), 3);
    assert_eq!(repaired.replay(0).unwrap().len(), 3);
}

#[test]
fn open_trims_torn_final_record_before_append() {
    let (dir, wal) = file_wal();
    let path = dir.path().join("00000001.log");
    {
        let mut wal = wal;
        wal.append_commit(1, &[RedoOp::DeleteNode { id: 7 }])
            .unwrap();
    }
    let valid_len = std::fs::metadata(&path).unwrap().len();
    append_torn_frame(&path);
    let torn_len = std::fs::metadata(&path).unwrap().len();

    let (mut wal, trimmed_tails) = Wal::open_with_report(
        Arc::new(NativeVfs::new(dir.path())),
        "",
        0,
        Error::WAL_PAYLOAD_CAP_BYTES,
    )
    .unwrap();
    assert_eq!(wal.lsn, 1);
    assert_eq!(
        trimmed_tails,
        vec![TrimmedTail {
            path: "00000001.log".to_string(),
            discarded_bytes: torn_len - valid_len,
        }],
        "the trim is reported with its segment and discarded byte count"
    );
    assert_eq!(std::fs::metadata(&path).unwrap().len(), valid_len);
    assert_eq!(wal.append_commit(2, &[]).unwrap(), 2);
    assert_eq!(wal.replay(0).unwrap().len(), 2);
}

/// One torn-header size on one VFS: the committed predecessor survives
/// byte for byte, the repaired segment takes the next commit, and a second
/// open replays both.
fn check_short_highest_recovers(vfs: Arc<dyn Vfs>, size: usize) {
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    wal.append_commit(1, &[]).unwrap();
    let first = crate::vfs::read_to_vec(&*vfs, "wal/00000001.log").unwrap();
    drop(wal);
    vfs.open("wal/00000002.log", VfsOpen::create_truncate())
        .unwrap()
        .write_all(&MAGIC[..size])
        .unwrap();
    let mut reopened = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    assert_eq!(reopened.replay(0).unwrap().len(), 1);
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, "wal/00000001.log").unwrap(),
        first
    );
    assert_eq!(reopened.append_commit(2, &[]).unwrap(), 2);
    drop(reopened);
    assert_eq!(
        Wal::open(vfs, "wal", 0).unwrap().replay(0).unwrap().len(),
        2
    );
}

#[test]
fn every_short_or_empty_highest_magic_prefix_recovers_on_memory_and_native() {
    // size 0 is the segment file created but stopped before its magic
    // was written; 1..8 are the torn header prefixes.
    for size in 0..MAGIC.len() {
        check_short_highest_recovers(Arc::new(MemoryVfs::new()), size);
        let dir = tempfile::tempdir().unwrap();
        check_short_highest_recovers(Arc::new(NativeVfs::new(dir.path())), size);
    }
}

/// The error a failed [`Wal::open`] reports (`Wal` is not `Debug`).
fn open_error(vfs: Arc<dyn Vfs>, prefix: &str) -> Error {
    match Wal::open(vfs, prefix, 0) {
        Err(err) => err,
        Ok(_) => panic!("the open was expected to fail"),
    }
}

/// A two-segment WAL whose committed predecessor is valid — or
/// CRC-corrupted at its first frame header when `corrupt_predecessor` — and
/// whose highest segment holds exactly `bad` bytes: the store a stop between
/// the new segment's creation and its magic write leaves behind. The shared
/// fixture of the short-magic repair tests.
fn wal_with_committed_prefix_and_short_highest(
    bad: &[u8],
    corrupt_predecessor: bool,
) -> Arc<dyn Vfs> {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    wal.append_commit(1, &[]).unwrap();
    drop(wal);
    if corrupt_predecessor {
        let mut corrupt = crate::vfs::read_to_vec(&*vfs, "wal/00000001.log").unwrap();
        // A payload byte, not the layout-dependent frame-header field.
        *corrupt.last_mut().unwrap() ^= 1;
        crate::vfs::atomic_write(&*vfs, "wal/00000001.log", &corrupt).unwrap();
    }
    vfs.open("wal/00000002.log", VfsOpen::create_truncate())
        .unwrap()
        .write_all(bad)
        .unwrap();
    vfs
}

/// A mismatching short header on the highest segment is not a torn magic:
/// repair leaves it alone and open fails on the truncation.
#[test]
fn short_magic_repair_requires_exact_prefix() {
    let vfs = wal_with_committed_prefix_and_short_highest(b"MZ", false);
    let err = open_error(Arc::clone(&vfs), "wal");
    assert!(
        err.to_string().contains("truncated WAL magic"),
        "unexpected error: {err}"
    );
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, "wal/00000002.log").unwrap(),
        b"MZ".as_slice()
    );
}

/// A bad CRC in the predecessor must be reported before touching even an
/// otherwise repairable highest magic — empty or torn prefix alike.
#[test]
fn short_magic_repair_requires_clean_predecessor() {
    for bad in [b"".as_slice(), &MAGIC[..2]] {
        let vfs = wal_with_committed_prefix_and_short_highest(bad, true);
        let err = open_error(Arc::clone(&vfs), "wal");
        assert!(
            err.to_string().contains("WAL checksum mismatch"),
            "unexpected error: {err}"
        );
        assert_eq!(
            crate::vfs::read_to_vec(&*vfs, "wal/00000002.log").unwrap(),
            bad
        );
    }
}

#[test]
fn empty_closed_segment_after_relaxed_rotation_recovers() {
    let vfs = wal_with_empty_closed_segment();
    let wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    assert_eq!(wal.lsn, 1);
    let recs = wal.replay(0).unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].lsn, 1);
}

#[test]
fn readonly_open_recovers_over_an_empty_closed_segment() {
    let vfs = wal_with_empty_closed_segment();
    let wal =
        Wal::open_readonly(vfs as Arc<dyn Vfs>, "wal", 0, Error::WAL_PAYLOAD_CAP_BYTES).unwrap();
    assert_eq!(wal.lsn, 1);
    assert_eq!(wal.replay(0).unwrap().len(), 1);
}

#[test]
fn non_magic_short_closed_segment_still_fails_open() {
    let vfs = wal_with_empty_closed_segment();
    vfs.open("wal/00000002.log", VfsOpen::create_truncate())
        .unwrap()
        .write_all(b"XYZ")
        .unwrap();
    let err = open_error(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal");
    assert!(matches!(err, Error::Storage(_)), "{err}");
    assert!(err.to_string().contains("truncated WAL magic"), "{err}");
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, "wal/00000002.log").unwrap(),
        b"XYZ"
    );
}

#[test]
fn checkpoint_pin_skips_a_frameless_closed_tail() {
    let vfs = wal_with_empty_closed_segment();
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    assert_eq!(wal.checkpoint_pin().0, 1);
    wal.append_record(2, &[]).unwrap();
    wal.rotate().unwrap();
    assert_eq!(wal.checkpoint_pin().0, 2);
}

#[test]
fn recycling_removes_an_empty_closed_segment() {
    let vfs = wal_with_empty_closed_segment();
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    wal.append_record(2, &[]).unwrap();
    assert_eq!(wal.checkpoint_pin().0, 1);
    wal.recycle(1).unwrap();
    assert!(!vfs.exists("wal/00000001.log").unwrap());
    assert!(!vfs.exists("wal/00000002.log").unwrap());
    assert_eq!(
        wal.replay(0)
            .unwrap()
            .iter()
            .map(|r| r.lsn)
            .collect::<Vec<_>>(),
        vec![2]
    );
}

/// A short *closed* segment is skipped as frameless only when its contents
/// are a proper magic prefix (a torn relaxed rotation); any other short
/// content is corruption and stays a hard error.
#[test]
fn short_closed_segment_magic_prefix_is_frameless_and_other_content_fails() {
    // Non-prefix content on the closed segment is corruption, not a torn
    // rotation: the open fails and leaves the bytes alone.
    let vfs = Arc::new(MemoryVfs::new());
    vfs.create_dir_all("wal").unwrap();
    vfs.open("wal/00000001.log", VfsOpen::create_truncate())
        .unwrap()
        .write_all(b"XYZ")
        .unwrap();
    write_magic(&*vfs, "wal/00000002.log", MAGIC).unwrap();
    let err = open_error(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal");
    assert!(
        err.to_string().contains("truncated WAL magic"),
        "unexpected error: {err}"
    );
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, "wal/00000001.log").unwrap(),
        b"XYZ"
    );

    // A proper magic prefix on the closed segment is a torn relaxed
    // rotation: it holds no frame, is skipped, and the open succeeds over
    // the healthy highest segment.
    let vfs = Arc::new(MemoryVfs::new());
    vfs.create_dir_all("wal").unwrap();
    vfs.open("wal/00000001.log", VfsOpen::create_truncate())
        .unwrap()
        .write_all(&MAGIC[..3])
        .unwrap();
    write_magic(&*vfs, "wal/00000002.log", MAGIC).unwrap();
    let wal = Wal::open(vfs as Arc<dyn Vfs>, "wal", 0).unwrap();
    assert_eq!(wal.lsn, 0);
    assert!(wal.replay(0).unwrap().is_empty());
}

#[test]
fn open_rejects_corruption_in_closed_segment() {
    use std::io::{Seek, Write};

    let (dir, wal) = file_wal();
    {
        let mut wal = wal;
        wal.append_commit(1, &[RedoOp::DeleteNode { id: 7 }])
            .unwrap();
        wal.rotate().unwrap();
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join("00000001.log"))
        .unwrap();
    file.seek(SeekFrom::Start(16)).unwrap();
    file.write_all(b"!").unwrap();
    let reopened = Wal::open(Arc::new(NativeVfs::new(dir.path())), "", 0);
    assert!(matches!(reopened, Err(Error::Storage(_))));
}

/// A MemoryVfs holding one segment whose frames were replaced by zeros
/// from the first frame boundary to EOF — the image an unsynced length
/// extension leaves. Returns the VFS and the segment's length.
fn zero_filled_active_tail() -> (Arc<dyn Vfs>, u64) {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    wal.append_record(1, &[RedoOp::DeleteNode { id: 7 }])
        .unwrap();
    drop(wal);
    let path = "wal/00000001.log";
    let len = vfs.metadata(path).unwrap().len;
    let mut image = MAGIC.to_vec();
    image.resize(len as usize, 0);
    vfs.open(path, VfsOpen::create_truncate())
        .unwrap()
        .write_all(&image)
        .unwrap();
    (vfs, len)
}

/// A zero-filled tail on the active segment is an unsynced extension, not a
/// written frame: the open trims it and reports the discarded bytes.
#[test]
fn open_trims_zero_filled_tail_on_active_segment() {
    let (vfs, len) = zero_filled_active_tail();
    let (wal, trimmed_tails) =
        Wal::open_with_report(Arc::clone(&vfs), "wal", 0, Error::WAL_PAYLOAD_CAP_BYTES).unwrap();
    assert_eq!(wal.lsn, 0);
    assert!(wal.replay(0).unwrap().is_empty());
    assert_eq!(
        trimmed_tails,
        vec![TrimmedTail {
            path: "wal/00000001.log".to_string(),
            discarded_bytes: len - MAGIC.len() as u64,
        }]
    );
}

/// A zero-filled tail on a closed segment (left by a relaxed rotation) is
/// trimmed like an incomplete frame: when earlier frames stay intact, the
/// active segment's contiguous records survive; when an earlier frame itself
/// was lost, recovery stops at the last contiguous prefix and never applies
/// frames above the LSN hole (INV-DUR-3(3)).
#[test]
fn open_trims_zero_filled_tail_on_closed_segment_after_relaxed_rotate() {
    // Intact frame 1 followed by a zero-filled tail in segment 1, then frame 2
    // in segment 2: the zero tail is trimmed and both contiguous frames survive.
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    wal.append_record(1, &[RedoOp::DeleteNode { id: 7 }])
        .unwrap();
    wal.rotate_relaxed().unwrap();
    wal.append_record(2, &[]).unwrap();
    drop(wal);
    let closed = "wal/00000001.log";
    let mut with_tail = crate::vfs::read_to_vec(&*vfs, closed).unwrap();
    with_tail.extend_from_slice(&[0u8; 32]);
    vfs.open(closed, VfsOpen::create_truncate())
        .unwrap()
        .write_all(&with_tail)
        .unwrap();
    let wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    assert_eq!(wal.lsn, 2);
    let recs = wal.replay(0).unwrap();
    assert_eq!(recs.len(), 2);
    assert_eq!((recs[0].lsn, recs[0].commit_ts), (1, 1));
    assert_eq!((recs[1].lsn, recs[1].commit_ts), (2, 2));

    // When frame 1 itself is lost to zero-fill, frame 2 sits above an LSN hole:
    // recovery must stop at prefix 0 and trim frame 2 rather than apply a
    // non-prefix state.
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    wal.append_record(1, &[RedoOp::DeleteNode { id: 7 }])
        .unwrap();
    wal.rotate_relaxed().unwrap();
    wal.append_record(2, &[]).unwrap();
    drop(wal);
    let len = vfs.metadata(closed).unwrap().len;
    let mut image = MAGIC.to_vec();
    image.resize(len as usize, 0);
    vfs.open(closed, VfsOpen::create_truncate())
        .unwrap()
        .write_all(&image)
        .unwrap();
    let wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    assert_eq!(wal.lsn, 0);
    assert!(wal.replay(0).unwrap().is_empty());
}

/// An all-zero 8-byte frame header followed by non-zero bytes is an
/// out-of-order unsynced writeback (ADR-1028), not corruption: the open
/// recovers the valid prefix before the zero header and trims the tail.
#[test]
fn open_trims_all_zero_header_followed_by_nonzero_bytes() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    vfs.create_dir_all("wal").unwrap();
    let path = "wal/00000001.log";
    let mut image = MAGIC.to_vec();
    image.extend_from_slice(&[0u8; 8]);
    image.push(0xFF);
    vfs.open(path, VfsOpen::create_truncate())
        .unwrap()
        .write_all(&image)
        .unwrap();
    let wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    assert_eq!(wal.lsn, 0);
    assert!(wal.replay(0).unwrap().is_empty());
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, path).unwrap(),
        MAGIC.to_vec()
    );
}

/// A durable prefix followed by an all-zero 8-byte header and non-zero
/// unsynced bytes recovers the durable prefix and trims the out-of-order tail
/// (ADR-1028), on both active and relaxed-rotated closed segments.
#[test]
fn open_recovers_prefix_before_out_of_order_zero_header() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    wal.append_commit(1, &[RedoOp::DeleteNode { id: 7 }])
        .unwrap();
    drop(wal);
    let path = "wal/00000001.log";
    let valid = crate::vfs::read_to_vec(&*vfs, path).unwrap();
    let mut image = valid.clone();
    image.extend_from_slice(&[0u8; 8]);
    image.extend_from_slice(b"later unsynced page bytes");
    vfs.open(path, VfsOpen::create_truncate())
        .unwrap()
        .write_all(&image)
        .unwrap();

    // Read-only open recovers the prefix without trimming.
    let ro = Wal::open_readonly(Arc::clone(&vfs), "wal", 0, Error::WAL_PAYLOAD_CAP_BYTES).unwrap();
    assert_eq!(ro.lsn, 1);
    assert_eq!(ro.replay(0).unwrap().len(), 1);
    assert_eq!(crate::vfs::read_to_vec(&*vfs, path).unwrap(), image);
    drop(ro);

    // Writable open recovers the prefix and trims the out-of-order tail.
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    assert_eq!(wal.lsn, 1);
    let recs = wal.replay(0).unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].lsn, 1);
    assert_eq!(crate::vfs::read_to_vec(&*vfs, path).unwrap(), valid);

    // Subsequent appends and reopen work cleanly after the trim.
    wal.append_commit(2, &[RedoOp::DeleteNode { id: 8 }])
        .unwrap();
    drop(wal);
    let reopened = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    assert_eq!(reopened.lsn, 2);
    assert_eq!(reopened.replay(0).unwrap().len(), 2);
}

/// A relaxed-rotated active segment whose unsynced magic reads as `[0u8; 8]`
/// while a later unsynced append landed out of order (ADR-1028) is repaired to
/// a clean magic on writable open, skipped on read-only open, and still refused
/// if it is a sole non-first segment without a covering checkpoint.
#[test]
fn open_repairs_out_of_order_zero_magic_on_relaxed_rotated_segment() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    wal.append_commit(1, &[RedoOp::DeleteNode { id: 7 }])
        .unwrap();
    wal.rotate_relaxed().unwrap();
    wal.append_record(2, &[RedoOp::DeleteNode { id: 8 }])
        .unwrap();
    drop(wal);
    let active = "wal/00000002.log";
    let mut image = crate::vfs::read_to_vec(&*vfs, active).unwrap();
    image[..MAGIC.len()].fill(0);
    vfs.open(active, VfsOpen::create_truncate())
        .unwrap()
        .write_all(&image)
        .unwrap();

    // Read-only open skips the zero-magic active segment without modifying it.
    let ro = Wal::open_readonly(Arc::clone(&vfs), "wal", 0, Error::WAL_PAYLOAD_CAP_BYTES).unwrap();
    assert_eq!(ro.lsn, 1);
    assert_eq!(ro.replay(0).unwrap().len(), 1);
    assert_eq!(crate::vfs::read_to_vec(&*vfs, active).unwrap(), image);
    drop(ro);

    // Writable open repairs the active segment to a clean 8-byte magic.
    let wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    assert_eq!(wal.lsn, 1);
    assert_eq!(wal.replay(0).unwrap().len(), 1);
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, active).unwrap(),
        MAGIC.to_vec()
    );

    // A sole non-first segment with zeroed magic and no covering checkpoint stays refused.
    let mut sole_zero = vec![0u8; MAGIC.len()];
    sole_zero.extend_from_slice(b"unsynced frame");
    let sole = sole_segment(2, &sole_zero);
    let err = open_error(sole, "wal");
    assert!(
        err.to_string().contains("no checkpoint covers"),
        "unexpected error: {err}"
    );
}

/// A closed interior segment with a zeroed 8-byte magic or a zeroed frame
/// header followed by non-zero bytes is corruption and stays a hard error
/// without modifying any byte (ADR-1028).
#[test]
fn open_rejects_zeroed_magic_or_nonzero_after_zero_header_on_closed_segment() {
    // Case 1: closed segment with an all-zero 8-byte magic.
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    wal.append_commit(1, &[RedoOp::DeleteNode { id: 7 }])
        .unwrap();
    wal.rotate().unwrap();
    wal.append_commit(2, &[RedoOp::DeleteNode { id: 8 }])
        .unwrap();
    drop(wal);
    let closed = "wal/00000001.log";
    let mut zero_magic = crate::vfs::read_to_vec(&*vfs, closed).unwrap();
    zero_magic[..MAGIC.len()].fill(0);
    vfs.open(closed, VfsOpen::create_truncate())
        .unwrap()
        .write_all(&zero_magic)
        .unwrap();
    let err = open_error(Arc::clone(&vfs), "wal");
    assert!(
        err.to_string().contains("invalid WAL magic"),
        "unexpected error: {err}"
    );
    assert_eq!(crate::vfs::read_to_vec(&*vfs, closed).unwrap(), zero_magic);

    // Case 2: closed segment with a zeroed frame header followed by non-zero bytes.
    let mut zero_hdr = MAGIC.to_vec();
    zero_hdr.extend_from_slice(&[0u8; 8]);
    zero_hdr.push(0xFF);
    vfs.open(closed, VfsOpen::create_truncate())
        .unwrap()
        .write_all(&zero_hdr)
        .unwrap();
    let err = open_error(Arc::clone(&vfs), "wal");
    assert!(
        err.to_string().contains("invalid WAL payload length 0"),
        "unexpected error: {err}"
    );
    assert_eq!(crate::vfs::read_to_vec(&*vfs, closed).unwrap(), zero_hdr);
}

/// A zero-length header with a nonzero crc field is not the zero-fill shape:
/// the open fails and leaves every byte unchanged.
#[test]
fn open_rejects_zero_length_header_with_nonzero_crc() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    vfs.create_dir_all("wal").unwrap();
    let path = "wal/00000001.log";
    let mut image = MAGIC.to_vec();
    image.extend_from_slice(&1u32.to_le_bytes());
    image.extend_from_slice(&0u32.to_le_bytes());
    vfs.open(path, VfsOpen::create_truncate())
        .unwrap()
        .write_all(&image)
        .unwrap();
    let err = open_error(Arc::clone(&vfs), "wal");
    assert!(
        err.to_string().contains("invalid WAL payload length 0"),
        "unexpected error: {err}"
    );
    assert_eq!(crate::vfs::read_to_vec(&*vfs, path).unwrap(), image);
}

/// A read-only open tolerates a zero-filled tail but never trims it.
#[test]
fn open_readonly_leaves_zero_filled_tail_unchanged() {
    let (vfs, _) = zero_filled_active_tail();
    let path = "wal/00000001.log";
    let before = crate::vfs::read_to_vec(&*vfs, path).unwrap();
    let wal = Wal::open_readonly(Arc::clone(&vfs), "wal", 0, Error::WAL_PAYLOAD_CAP_BYTES).unwrap();
    assert_eq!(wal.lsn, 0);
    assert!(wal.replay(0).unwrap().is_empty());
    assert_eq!(crate::vfs::read_to_vec(&*vfs, path).unwrap(), before);
}

/// `rotate_relaxed` does not barrier the rotated-out segment, so a crash
/// can leave a torn frame on a *closed* file. Open must trim that suffix
/// instead of failing the database.
#[test]
fn open_trims_torn_tail_on_closed_segment_after_relaxed_rotate() {
    let (dir, wal) = file_wal();
    let closed = dir.path().join("00000001.log");
    {
        let mut wal = wal;
        wal.append_record(1, &[RedoOp::DeleteNode { id: 7 }])
            .unwrap();
        wal.rotate_relaxed().unwrap();
        wal.append_record(2, &[]).unwrap();
    }
    let valid_len = std::fs::metadata(&closed).unwrap().len();
    append_torn_frame(&closed);

    let wal = Wal::open(Arc::new(NativeVfs::new(dir.path())), "", 0).unwrap();
    assert_eq!(wal.lsn, 2);
    assert_eq!(std::fs::metadata(&closed).unwrap().len(), valid_len);
    assert_eq!(wal.replay(0).unwrap().len(), 2);
}

/// A WAL whose only segment is `id` holding exactly `body`.
fn sole_segment(id: u32, body: &[u8]) -> Arc<MemoryVfs> {
    let vfs = Arc::new(MemoryVfs::new());
    vfs.create_dir_all("wal").unwrap();
    vfs.open(&segment_path("wal", id), VfsOpen::create_truncate())
        .unwrap()
        .write_all(body)
        .unwrap();
    vfs
}

/// A sole first segment shorter than the magic is a torn store creation: the
/// crash fell between the segment's create and its magic write, and fewer
/// than 8 bytes can hold no frame, so the open completes the magic and
/// recovers empty.
#[test]
fn sole_first_segment_empty_recovers_empty_and_repairs_magic() {
    let vfs = sole_segment(1, b"");
    let wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    assert_eq!(wal.lsn, 0);
    assert!(wal.replay(0).unwrap().is_empty());
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, "wal/00000001.log").unwrap(),
        MAGIC
    );
}

/// The same torn store creation cut after a partial magic write: a proper
/// magic prefix is completed to the whole magic.
#[test]
fn sole_first_segment_magic_prefix_recovers_empty_and_repairs_magic() {
    let vfs = sole_segment(1, &MAGIC[..3]);
    let wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    assert_eq!(wal.lsn, 0);
    assert!(wal.replay(0).unwrap().is_empty());
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, "wal/00000001.log").unwrap(),
        MAGIC
    );
}

/// Short content that is not a magic prefix is corruption, not a torn
/// creation: the open fails on the truncation and leaves the bytes alone.
#[test]
fn sole_first_segment_non_prefix_short_magic_fails_unchanged() {
    let vfs = sole_segment(1, b"XYZ");
    let err = match Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0) {
        Err(err) => err,
        Ok(_) => panic!("a non-prefix short header must fail the open"),
    };
    assert!(matches!(err, Error::Storage(_)), "{err}");
    assert!(
        err.to_string().contains("truncated WAL magic"),
        "unexpected error: {err}"
    );
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, "wal/00000001.log").unwrap(),
        b"XYZ"
    );
}

/// A sole empty segment with id > FIRST_SEGMENT_ID under a published
/// checkpoint is a torn creation or rotation whose predecessors were
/// recycled — it holds no frame, so the open repairs its magic and recovers
/// at the checkpoint.
#[test]
fn sole_non_first_segment_empty_recovers_and_repairs() {
    let vfs = sole_segment(2, b"");
    let wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 1).unwrap();
    assert_eq!(wal.lsn, 1);
    assert!(wal.replay(0).unwrap().is_empty());
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, "wal/00000002.log").unwrap(),
        MAGIC
    );
}

/// Without a checkpoint a sole short non-first segment means directory
/// damage outside the crash model: opening it as a fresh store would present
/// an empty store where data may have existed, so the open refuses and
/// leaves the bytes alone.
#[test]
fn sole_non_first_segment_empty_without_checkpoint_refuses() {
    let vfs = sole_segment(2, b"");
    let err = match Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0) {
        Err(err) => err,
        Ok(_) => panic!("an uncovered sole short non-first segment must fail the open"),
    };
    assert!(matches!(err, Error::Storage(_)), "{err}");
    let message = err.to_string();
    assert!(
        message.contains("wal/00000002.log") && message.contains("no checkpoint covers"),
        "unexpected error: {message}"
    );
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, "wal/00000002.log").unwrap(),
        b""
    );
}

/// A read-only open refuses the same uncovered sole short non-first segment.
#[test]
fn readonly_open_refuses_sole_non_first_short_segment_without_checkpoint() {
    let vfs = sole_segment(2, b"");
    let err = match Wal::open_readonly(
        Arc::clone(&vfs) as Arc<dyn Vfs>,
        "wal",
        0,
        Error::WAL_PAYLOAD_CAP_BYTES,
    ) {
        Err(err) => err,
        Ok(_) => panic!("an uncovered sole short non-first segment must fail a read-only open"),
    };
    assert!(matches!(err, Error::Storage(_)), "{err}");
    let message = err.to_string();
    assert!(
        message.contains("wal/00000002.log") && message.contains("no checkpoint covers"),
        "unexpected error: {message}"
    );
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, "wal/00000002.log").unwrap(),
        b""
    );
}

/// Non-prefix short content on a sole non-first segment stays corruption:
/// the open fails on the truncation and leaves the bytes alone.
#[test]
fn sole_non_first_segment_non_prefix_short_magic_fails_unchanged() {
    let vfs = sole_segment(2, b"XYZ");
    let err = match Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0) {
        Err(err) => err,
        Ok(_) => panic!("a non-prefix short header must fail the open"),
    };
    assert!(matches!(err, Error::Storage(_)), "{err}");
    assert!(
        err.to_string().contains("truncated WAL magic"),
        "unexpected error: {err}"
    );
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, "wal/00000002.log").unwrap(),
        b"XYZ"
    );
}

/// A read-only open treats a short sole first segment as frameless: the
/// torn creation holds no frame, so the open succeeds empty and leaves the
/// bytes untouched.
#[test]
fn readonly_open_tolerates_empty_sole_first_segment() {
    let vfs = sole_segment(1, b"");
    let wal = Wal::open_readonly(
        Arc::clone(&vfs) as Arc<dyn Vfs>,
        "wal",
        0,
        Error::WAL_PAYLOAD_CAP_BYTES,
    )
    .unwrap();
    assert_eq!(wal.lsn, 0);
    assert_eq!(
        crate::vfs::read_to_vec(&*vfs, "wal/00000001.log").unwrap(),
        b""
    );
}
