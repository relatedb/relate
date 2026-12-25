//! What a WAL says about its own segments: the counts and flags the
//! checkpoint trigger, the open-time recovery and `store_info` read. Each
//! test drives the public behaviour through real rotation and appends and
//! compares it with the segment files themselves, so a wrong count, a flipped
//! comparison or a constant answer is observable.

use super::*;

/// The segment files under `wal/`, as full paths, read independently of the
/// WAL's own listing: every `NNNNNNNN.log` (eight digits) in the directory.
fn segment_files(vfs: &dyn Vfs) -> Vec<String> {
    let mut paths: Vec<String> = vfs
        .list_dir("wal")
        .unwrap()
        .into_iter()
        .filter(|n| {
            n.strip_suffix(".log")
                .is_some_and(|stem| stem.len() == 8 && stem.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|n| format!("wal/{n}"))
        .collect();
    paths.sort();
    paths
}

#[test]
fn an_empty_store_has_no_segments_and_a_wal_creates_the_first() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    assert!(!has_segments(&*vfs, "wal").unwrap());
    assert_eq!(segment_count(&*vfs, "wal").unwrap(), 0);

    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    append_n(&mut wal, 2);
    assert!(has_segments(&*vfs, "wal").unwrap());
    assert_eq!(segment_count(&*vfs, "wal").unwrap(), 1);
}

#[test]
fn the_segment_count_follows_every_rotation() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    for expected in 1..=3u32 {
        append_n(&mut wal, 1);
        assert_eq!(segment_count(&*vfs, "wal").unwrap(), expected);
        assert_eq!(
            segment_files(&*vfs).len(),
            expected as usize,
            "the count is the number of segment files"
        );
        wal.rotate().unwrap();
        assert_eq!(segment_count(&*vfs, "wal").unwrap(), expected + 1);
    }
}

#[test]
fn the_data_bytes_are_the_summed_size_of_every_segment_file() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    let target = crate::StoreTarget::from_vfs(Arc::clone(&vfs));
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).unwrap();
    let on_disk = |vfs: &dyn Vfs| -> u64 {
        segment_files(vfs)
            .iter()
            .map(|path| crate::vfs::read_to_vec(vfs, path).unwrap().len() as u64)
            .sum()
    };

    append_n(&mut wal, 3);
    let one_segment = wal_data_bytes(&target).unwrap();
    assert_eq!(one_segment, on_disk(&*vfs));
    assert!(
        one_segment > 8,
        "a segment holding records is more than its magic"
    );

    wal.rotate().unwrap();
    append_n(&mut wal, 2);
    let two_segments = wal_data_bytes(&target).unwrap();
    assert_eq!(two_segments, on_disk(&*vfs));
    assert!(
        two_segments > one_segment,
        "a second segment adds its own bytes"
    );
}

#[test]
fn closed_segments_are_counted_and_flagged_from_the_first_rotation_on() {
    let (_dir, mut wal) = file_wal();
    assert_eq!(wal.closed_segments(), 0);
    assert!(!wal.has_closed_segments());

    append_n(&mut wal, 2);
    assert_eq!(wal.closed_segments(), 0, "the open segment is not closed");
    assert!(!wal.has_closed_segments());

    wal.rotate().unwrap();
    assert_eq!(wal.closed_segments(), 1);
    assert!(wal.has_closed_segments());

    append_n(&mut wal, 1);
    wal.rotate().unwrap();
    assert_eq!(wal.closed_segments(), 2);
    assert!(wal.has_closed_segments());
}

#[test]
fn recycling_every_closed_segment_clears_the_closed_flags() {
    let (_dir, mut wal) = file_wal();
    append_n(&mut wal, 3);
    let cut = wal.rotate().unwrap();
    assert!(wal.has_closed_segments());
    wal.recycle(cut).unwrap();
    assert_eq!(wal.closed_segments(), 0);
    assert!(!wal.has_closed_segments());
}

#[test]
fn a_wal_is_uncheckpointed_by_open_records_or_by_a_closed_segment_alone() {
    let (_dir, mut wal) = file_wal();
    assert!(
        !wal.has_uncheckpointed(),
        "a fresh WAL holds nothing to dump"
    );

    append_n(&mut wal, 2);
    assert!(wal.has_uncheckpointed(), "records in the open segment");
    assert!(!wal.has_closed_segments());

    // Rotation moves the records into a closed segment and leaves the open
    // one empty: only the closed segment makes this WAL uncheckpointed.
    let cut = wal.rotate().unwrap();
    assert_eq!(wal.commits, 0);
    assert!(wal.has_closed_segments());
    assert!(
        wal.has_uncheckpointed(),
        "a closed segment waiting for its dump"
    );

    wal.recycle(cut).unwrap();
    assert!(
        !wal.has_uncheckpointed(),
        "nothing left once the dump recycled it"
    );
}
