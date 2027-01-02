//! The segment scanner's contracts as callers see them: which names are
//! segments, how a header classifies, what a first segment syncs, which
//! offsets a scan refuses, what a read-only scan leaves untrimmed, when an
//! unwritten sole segment is tolerated, and how paged reads resume across
//! closed segments. Each test compares with an independent reference (the
//! written records, the segment file, the VFS event trace).

use super::lifecycle::TraceVfs;
use super::*;
use relate_test_support::crash_vfs::VfsEvent;

fn lsns(records: &[WalRecord]) -> Vec<u64> {
    records.iter().map(|r| r.lsn).collect()
}

#[test]
fn only_eight_digit_log_names_are_segments() {
    assert_eq!(parse_seg_name("00000001.log"), Some(1));
    assert_eq!(parse_seg_name("00000042.log"), Some(42));
    for name in [
        "1.log",
        "0000001.log",
        "000000001.log",
        "+0000001.log",
        "-0000001.log",
        "0000000a.log",
        "abcdefgh.log",
        "00000001.txt",
        "00000001",
    ] {
        assert_eq!(parse_seg_name(name), None, "{name}");
    }
}

#[test]
fn the_first_segment_syncs_its_parent_then_its_own_directory() {
    let nested = TraceVfs::new();
    write_empty_segment(&*nested, "wal").unwrap();
    let dirs = |trace: Vec<VfsEvent>| -> Vec<String> {
        trace
            .into_iter()
            .filter_map(|e| match e {
                VfsEvent::DirSync { dir } => Some(dir),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        dirs(nested.trace()),
        ["", "wal", "wal"],
        "a nested WAL syncs the parent that gained its entry"
    );

    let root = TraceVfs::new();
    write_empty_segment(&*root, "").unwrap();
    assert_eq!(
        dirs(root.trace()),
        ["", ""],
        "a root-level WAL has no parent to sync"
    );
}

fn vfs_with_file(bytes: &[u8]) -> (MemoryVfs, &'static str) {
    let vfs = MemoryVfs::new();
    let mut f = vfs.open("seg.log", VfsOpen::create_truncate()).unwrap();
    f.write_all(bytes).unwrap();
    (vfs, "seg.log")
}

#[test]
fn a_segment_header_classifies_by_its_bytes_and_length() {
    use SegmentHeader::*;
    let classify = |bytes: &[u8]| {
        let (vfs, path) = vfs_with_file(bytes);
        classify_segment_header(&vfs, path).unwrap()
    };
    assert!(
        matches!(classify(MAGIC), Whole),
        "exactly the magic is a whole header"
    );
    assert!(matches!(classify(&[0u8; 8]), Zeroed));
    assert!(matches!(classify(b"NOTAWAL!"), Invalid));
    assert!(matches!(classify(&MAGIC[..5]), ShortPrefix));
    assert!(matches!(classify(&[]), ShortPrefix));
    assert!(matches!(classify(&[0u8; 3]), Zeroed));
    assert!(matches!(classify(b"xyz"), Invalid));
}

#[test]
fn a_scan_refuses_an_offset_inside_the_header_or_past_the_end() {
    let (_dir, mut wal) = file_wal();
    append_n(&mut wal, 2);
    let len = wal.bytes;
    let vfs = NativeVfs::new(_dir.path());
    let scan_from = |start: u64| {
        let mut last_ts = 0;
        scan_seg(
            &vfs,
            "00000001.log",
            start,
            ScanWindow {
                from_lsn: 0,
                limit: usize::MAX,
                last_ts: &mut last_ts,
                expect_lsn: None,
            },
            SegSource {
                id: 1,
                active: true,
            },
            |_| Ok(()),
        )
    };
    for bad in [1, 7, len + 1] {
        let Err(err) = scan_from(bad) else {
            panic!("offset {bad} must be refused");
        };
        assert!(
            err.to_string().contains("invalid WAL offset"),
            "{bad}: {err}"
        );
    }
    assert!(
        scan_from(8).is_ok(),
        "the first frame boundary is a valid start"
    );
    assert!(
        scan_from(len).is_ok(),
        "the end of the file is a valid start"
    );
}

#[test]
fn a_read_only_scan_records_no_trim_for_a_torn_tail_and_a_writable_one_does() {
    let vfs = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
    append_n(&mut wal, 2);
    // Half a frame header after the last record: an incomplete tail.
    let mut f = vfs.open("00000001.log", VfsOpen::append_create()).unwrap();
    f.write_all(&[1, 2, 3]).unwrap();

    let ro = scan_segments(&*vfs, "", &[1], 0, ScanMode::ReadOnly).unwrap();
    assert!(
        ro.trims.is_empty(),
        "a read-only scan never schedules a trim"
    );
    assert!(ro.active_tail_kind.is_none());
    assert_eq!(ro.lsn, 2);

    let rw = scan_segments(&*vfs, "", &[1], 0, ScanMode::Writable).unwrap();
    assert_eq!(
        rw.trims.len(),
        1,
        "a writable scan schedules the tail for trimming"
    );
    assert!(rw.active_tail_kind.is_some());
    assert_eq!(rw.lsn, 2);
}

#[test]
fn an_unwritten_sole_segment_is_tolerated_only_where_a_checkpoint_or_the_first_id_explains_it() {
    let sole_zeroed = |id: u32| {
        let vfs = MemoryVfs::new();
        let mut f = vfs
            .open(&format!("{id:08}.log"), VfsOpen::create_truncate())
            .unwrap();
        f.write_all(&[0u8; 8]).unwrap();
        vfs
    };
    // Segment 2 alone with no checkpoint: segment 1 is missing and nothing
    // covers it, so an unwritten header cannot be waved through.
    let vfs = sole_zeroed(2);
    let Err(err) = scan_segments(&vfs, "", &[2], 0, ScanMode::Writable) else {
        panic!("an unwritten sole segment 2 with no checkpoint is a missing history");
    };
    assert!(err.to_string().contains("no checkpoint covers"), "{err}");
    // With a checkpoint, or as the first segment, it is the torn rotate it looks like.
    assert!(scan_segments(&vfs, "", &[2], 1, ScanMode::Writable).is_ok());
    assert!(scan_segments(&sole_zeroed(1), "", &[1], 0, ScanMode::Writable).is_ok());
}

/// Five records a segment: closed 1..=5, 6..=10, 11..=15 and the active 16..=20.
fn four_segments() -> (tempfile::TempDir, Wal) {
    let (dir, mut wal) = file_wal();
    for _ in 0..3 {
        append_n(&mut wal, 5);
        wal.rotate().unwrap();
    }
    append_n(&mut wal, 5);
    (dir, wal)
}

#[test]
fn paging_with_a_limit_walks_every_record_once_across_closed_segments() {
    let (_dir, mut wal) = four_segments();
    for limit in [1usize, 2, 3, 4, 7] {
        let mut seen = Vec::new();
        let mut from = 0;
        loop {
            let page = wal.records_after(from, limit).unwrap();
            if page.is_empty() {
                break;
            }
            assert!(page.len() <= limit);
            from = page.last().unwrap().lsn;
            seen.extend(lsns(&page));
        }
        assert_eq!(seen, (1..=20).collect::<Vec<_>>(), "limit {limit}");
    }
}

#[test]
fn a_fresh_handle_reads_from_the_middle_of_a_closed_segment() {
    let (dir, wal) = four_segments();
    drop(wal);
    for from in [0u64, 3, 5, 6, 7, 12, 14, 15, 19] {
        let mut wal = Wal::open(Arc::new(NativeVfs::new(dir.path())), "", 0).unwrap();
        let page = wal.records_after(from, 6).unwrap();
        let expected: Vec<u64> = ((from + 1)..=20).take(6).collect();
        assert_eq!(lsns(&page), expected, "from {from}");
    }
}

#[test]
fn a_resume_hint_is_the_position_the_next_page_starts_from() {
    let (_dir, mut wal) = file_wal();
    let mut end_of = Vec::new();
    for _ in 0..5 {
        append_n(&mut wal, 1);
        end_of.push(wal.bytes);
    }
    // A hint saying "lsn 2 was delivered, the next frame starts after lsn 3":
    // the read resumes there rather than rescanning from the header.
    wal.set_page_hint(Some(WalCursor {
        lsn: 2,
        seg_id: 1,
        offset: end_of[2],
        commit_ts: 3,
    }));
    assert_eq!(lsns(&wal.records_after(2, 16).unwrap()), vec![4, 5]);

    // A hint past the end of the segment is stale (the file is shorter than
    // the cursor says): the read starts over from the header.
    wal.set_page_hint(Some(WalCursor {
        lsn: 2,
        seg_id: 1,
        offset: end_of[4] + 1_000,
        commit_ts: 3,
    }));
    assert_eq!(lsns(&wal.records_after(2, 16).unwrap()), vec![3, 4, 5]);
}

#[test]
fn a_scan_counts_the_commits_past_the_checkpoint_in_the_active_segment() {
    let vfs = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
    append_n(&mut wal, 5);
    for (checkpoint, expected) in [(0, 5), (2, 3), (4, 1), (5, 0), (9, 0)] {
        let scan = scan_segments(&*vfs, "", &[1], checkpoint, ScanMode::ReadOnly).unwrap();
        assert_eq!(scan.current_commits, expected, "checkpoint {checkpoint}");
        assert_eq!(scan.lsn, 5.max(checkpoint));
    }
}
