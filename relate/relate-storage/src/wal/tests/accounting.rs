//! The WAL's own accounting and its refusals, seen from a caller: when a
//! checkpoint is due (ADR-0020), what `bytes` counts, when a barrier is
//! owed, which proofs the append accepts, and what the typed readers hand
//! back. Every test compares with something the WAL did not compute itself:
//! the segment file, the configured cap, or the records that were written.

use super::*;

/// A record whose frame is at least `size` bytes: one node with one label of
/// that length.
fn fat_record(size: usize) -> Vec<RedoOp> {
    vec![RedoOp::CreateNode {
        id: 1,
        labels: vec!["x".repeat(size)].into(),
        properties: Default::default(),
    }]
}

fn append_fat(wal: &mut Wal, size: usize) {
    let ts = wal.last_commit_ts + 1;
    wal.append_record(ts, &fat_record(size)).unwrap();
}

#[test]
fn a_non_durable_wal_is_due_a_checkpoint_at_256_commits_not_before() {
    let mut wal = Wal::memory();
    assert!(!wal.should_checkpoint(), "a fresh WAL owes nothing");
    append_n(&mut wal, 255);
    assert!(
        !wal.should_checkpoint(),
        "255 tiny commits are below both bounds"
    );
    append_n(&mut wal, 1);
    assert_eq!(wal.commits, 256);
    assert!(
        wal.should_checkpoint(),
        "the 256th commit reaches the commit bound alone"
    );
}

#[test]
fn a_non_durable_wal_is_due_a_checkpoint_by_bytes_alone_at_256_kib() {
    let mut wal = Wal::memory();
    append_fat(&mut wal, 100 * 1024);
    assert!(
        wal.bytes < 256 * 1024 && !wal.should_checkpoint(),
        "100 KiB in one commit is below the bound"
    );
    append_fat(&mut wal, 100 * 1024);
    assert!(wal.bytes < 256 * 1024 && !wal.should_checkpoint());
    append_fat(&mut wal, 100 * 1024);
    assert!(wal.bytes >= 256 * 1024, "{} bytes", wal.bytes);
    assert_eq!(wal.commits, 3);
    assert!(
        wal.should_checkpoint(),
        "the byte bound alone makes a checkpoint due"
    );
}

#[test]
fn a_durable_wal_does_not_ask_for_a_checkpoint_after_a_few_mebibytes() {
    let (_dir, mut wal) = file_wal();
    assert!(!wal.should_checkpoint(), "a fresh durable WAL owes nothing");
    for _ in 0..20 {
        append_fat(&mut wal, 200 * 1024);
    }
    assert!(wal.bytes > 3 * 1024 * 1024, "{} bytes", wal.bytes);
    assert!(
        !wal.should_checkpoint(),
        "a durable WAL checkpoints at 64 MiB or 10 000 commits, not after {} bytes and 20 commits",
        wal.bytes
    );
}

#[test]
fn bytes_is_the_length_of_the_active_segment_file() {
    let (dir, mut wal) = file_wal();
    append_n(&mut wal, 3);
    append_fat(&mut wal, 5_000);
    let on_disk = std::fs::metadata(dir.path().join("00000001.log"))
        .unwrap()
        .len();
    assert_eq!(
        wal.bytes, on_disk,
        "every frame is 8 header bytes plus its payload"
    );
    drop(wal);
    let reopened = Wal::open(Arc::new(NativeVfs::new(dir.path())), "", 0).unwrap();
    assert_eq!(reopened.bytes, on_disk, "the scan of the file agrees");
}

#[test]
fn a_durable_wal_owes_a_barrier_between_an_append_and_its_sync() {
    let (_dir, mut wal) = file_wal();
    wal.sync().unwrap();
    assert!(!wal.needs_sync(), "settled, and nothing appended since");
    wal.append_record(1, &[]).unwrap();
    assert!(
        wal.needs_sync(),
        "an appended frame is not durable until the barrier"
    );
    wal.sync().unwrap();
    assert!(!wal.needs_sync(), "the barrier settles the debt");
}

#[test]
fn the_payload_cap_is_the_one_the_wal_was_opened_with() {
    assert_eq!(Wal::memory().payload_cap(), Error::WAL_PAYLOAD_CAP_BYTES);
    let (wal, _) = Wal::open_with_report(Arc::new(MemoryVfs::new()), "wal", 0, 4_096).unwrap();
    assert_eq!(wal.payload_cap(), 4_096);
}

#[test]
fn a_record_exactly_at_the_cap_is_written_and_one_byte_over_is_refused() {
    // A refusal reports the length it measured, and the stamped payload (the
    // one the cap bounds) is longer than the encoding: chase the reported
    // length upward until the record fits, which is its exact stamped size.
    let ops = fat_record(1_000);
    let wal_with_cap = |cap: u64| {
        Wal::open_with_report(Arc::new(MemoryVfs::new()), "wal", 0, cap)
            .unwrap()
            .0
    };
    let mut len = 1;
    while let Some(err) = wal_with_cap(len).preflight_record(1, 1, &ops).err() {
        let Error::Capacity { used, .. } = err else {
            panic!("a capacity refusal, got {err}");
        };
        assert!(used > len, "the reported length exceeds the cap it broke");
        len = used;
    }

    let mut at_cap = wal_with_cap(len);
    assert_eq!(
        at_cap.append_record(1, &ops).unwrap().lsn,
        1,
        "a payload of exactly the cap fits"
    );

    let under = wal_with_cap(len - 1);
    let Some(err) = under.preflight_record(1, 1, &ops).err() else {
        panic!("one byte over the cap must be refused");
    };
    assert!(
        matches!(err, Error::Capacity { .. }),
        "a typed capacity refusal, got {err}"
    );
}

#[test]
fn a_proof_with_the_right_timestamp_but_the_wrong_lsn_is_refused_and_writes_nothing() {
    let mut wal = Wal::memory();
    let proofs = wal
        .preflight_group([
            (
                5,
                EncodedOps::encode_unmetered(&[], Error::WAL_PAYLOAD_CAP_BYTES).unwrap(),
            ),
            (
                6,
                EncodedOps::encode_unmetered(&[], Error::WAL_PAYLOAD_CAP_BYTES).unwrap(),
            ),
        ])
        .unwrap();
    let mut proofs = proofs.into_iter();
    let first = proofs.next().unwrap();
    let second = proofs.next().unwrap();

    // `second` is for lsn 2 with an advancing timestamp: only its lsn is wrong
    // while the log is still empty.
    assert!(wal.append_preflighted(second).is_err());
    assert_eq!(wal.lsn, 0);
    assert_eq!(wal.replay(0).unwrap().len(), 0);

    assert_eq!(wal.append_preflighted(first).unwrap().lsn, 1);
    assert_eq!(
        wal.replay(0)
            .unwrap()
            .iter()
            .map(|r| r.lsn)
            .collect::<Vec<_>>(),
        vec![1]
    );
}

#[test]
fn a_preflight_for_a_lsn_that_does_not_follow_the_tip_is_refused() {
    let wal = Wal::memory();
    for lsn in [0, 2, 5] {
        let Some(err) = wal.preflight_record(lsn, 1, &[]).err() else {
            panic!("lsn {lsn} does not follow the tip");
        };
        assert!(
            err.to_string().contains("LSN must advance"),
            "lsn {lsn}: {err}"
        );
    }
    assert!(wal.preflight_record(1, 1, &[]).is_ok());
}

#[test]
fn invalid_redo_ids_are_refused_by_the_validator_and_valid_ones_pass() {
    let bad = RedoOp::CreateNode {
        id: -1,
        labels: Default::default(),
        properties: Default::default(),
    };
    assert!(matches!(
        Wal::validate_redo_ids(&[bad]),
        Err(Error::Storage(_))
    ));
    let good = RedoOp::CreateNode {
        id: 7,
        labels: Default::default(),
        properties: Default::default(),
    };
    assert!(Wal::validate_redo_ids(&[good]).is_ok());
}

#[test]
fn for_each_after_hands_over_exactly_the_records_past_the_lsn() {
    let (_dir, mut wal) = file_wal();
    append_n(&mut wal, 5);
    let mut seen = Vec::new();
    wal.for_each_after(2, |r| {
        seen.push(r.lsn);
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, vec![3, 4, 5]);

    let mut none = 0;
    wal.for_each_after(5, |_| {
        none += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(none, 0, "nothing past the tip");

    let Some(err) = wal
        .for_each_after(0, |_| Err(Error::storage("stop here")))
        .err()
    else {
        panic!("the callback's error comes back");
    };
    assert!(err.to_string().contains("stop here"), "{err}");
}

#[test]
fn the_reported_encode_and_write_time_is_the_encode_time_plus_the_write_time() {
    // `encode_write_ns` is the proof's own encode time plus the wall time the
    // append spent writing. The write time is bounded by what a clock outside
    // the call measures, so the sum sits between the encode time and the
    // encode time plus that outer measurement: a difference or a product of
    // the two readings leaves the interval (or underflows) as soon as the
    // write takes a nanosecond.
    let mut wal = Wal::memory();
    for ts in 1..=200u64 {
        let proof = wal.preflight_record(ts, ts, &fat_record(2_000)).unwrap();
        let encode_ns = proof.encoded.encode_ns();
        let outer = Instant::now();
        let stats = wal.append_preflighted(proof).unwrap();
        let outer_ns = outer.elapsed().as_nanos() as u64;
        assert!(
            stats.encode_write_ns >= encode_ns,
            "record {ts}: {} ns reported, below the {encode_ns} ns encode time",
            stats.encode_write_ns
        );
        assert!(
            stats.encode_write_ns <= encode_ns + outer_ns,
            "record {ts}: {} ns reported, above {encode_ns} + {outer_ns} ns",
            stats.encode_write_ns
        );
    }
}
