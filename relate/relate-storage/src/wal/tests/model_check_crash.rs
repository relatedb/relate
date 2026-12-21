//! The crash and publication protocol of the write-ahead log, as a kla model.
//!
//! [`model_check_wal`](super::model_check_wal) models the WAL's lifecycle with
//! no notion of durability. This model adds the split the crash tier depends
//! on: for every segment what is *written* against what is *durable*, a
//! directory removal that is *pending* against *durable*, a checkpoint
//! manifest *written* against *durable*, and the phase of a checkpoint
//! publication. Its events are the engine's own steps (an append, a group
//! barrier, a rotation with or without a barrier, a checkpoint pin, the
//! manifest write and its directory sync, a recycle, a WAL directory sync)
//! plus the two environment events a crash adds: a power loss, which keeps
//! only what is durable, and a restart.
//!
//! It checks three statements of the durability invariants
//! (`docs/verification/invariants.md`), each over every power-loss image the
//! events reach:
//!
//! - **INV-DUR-3(1)**: a segment's directory entry is removed only once a
//!   checkpoint covering every LSN it holds is durably published.
//! - **INV-DUR-3(3)**: what a crash loses is a suffix of commit order: no
//!   LSN survives above one that does not.
//! - **INV-DUR-1 (full)**: every acknowledged commit survives.
//!
//! The protocol is the fixed engine's (ADR-1011): a relaxed rotation closes
//! its segment with no barrier, and any later barrier covers every earlier
//! unsynced segment before the active one; a reopened log adopts its active
//! segment unsynced, so the first barrier or rotation covers it. The engine
//! side of those rules is pinned in `lifecycle.rs`
//! (`relaxed_rotation_then_sync_barriers_the_closed_segment_before_the_active`,
//! `rotate_without_sync_still_barriers`,
//! `reopen_adopts_the_active_segment_unsynced_and_sync_barriers_it`); a change
//! to one of them is a change to this model.
//!
//! A restart after a power loss compacts the segments the loss removed, and
//! recovery skips a non-highest segment shorter than the magic (it holds no
//! frame: acknowledging syncs the file); a conformance test ties that to the
//! engine, so the model drops the segment on restart. The byte-level defects
//! the model cannot express (no bytes in it) are held by the crash model
//! (`tests/recovery_crash_exhaustive`).

use std::sync::Arc;

use super::super::Wal;
use crate::NativeVfs;
use kla::{Disabled, Error, Explore, Machine};

/// The highest LSN an append may reach.
const MAX_LSN: u8 = 3;
/// Segment files one run can hold, counting removed entries until a restart
/// after a power loss compacts them.
const MAX_SEGS: usize = 3;

/// The one deliberate bug the model reproduces, or none: the fixed protocol.
/// Each bug is a negative control that proves the checks catch what they claim to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Defect {
    None,
    /// Recycle once the manifest is written, before it is durable.
    RecycleBeforeDurable,
    /// A barrier covers only the active segment, the engine before ADR-1011
    /// (a relaxed rotation then leaves a hole).
    BarrierCoversOnlyActive,
}

/// A segment's directory entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Entry {
    Present,
    /// `remove_file` ran, its directory sync did not: a power loss can bring
    /// the segment back.
    RemovalPending,
    /// The removal is durable.
    Gone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Seg {
    /// The LSN of the first record this segment can hold.
    first: u8,
    /// The highest LSN written to it (`first - 1` when empty).
    written: u8,
    /// The highest LSN a power loss keeps.
    durable: u8,
    /// Its directory entry survives a power loss.
    created_durable: bool,
    /// The segment's magic is on the disk: a power loss leaves a file at
    /// least that long.
    magic_durable: bool,
    entry: Entry,
}

impl Seg {
    fn holds(&self, lsn: u8) -> bool {
        self.first <= lsn && lsn <= self.written
    }
}

/// A checkpoint publication in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Phase {
    Idle,
    /// The WAL is rotated and its pin taken: every LSN up to it is in a
    /// closed segment.
    Pinned(u8),
    /// The manifest is written; its directory is not yet synced.
    Written(u8),
    /// The manifest is durable: recycling may start.
    Durable(u8),
}

/// Whether the store is running or sitting as a power-loss image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Run {
    Running,
    /// A power loss happened; only a restart follows.
    Lost,
    /// The process died inside a rotation, the disk untouched by a power
    /// loss: only a restart follows, over everything that was written.
    Killed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CrashModel {
    defect: Defect,
    segs: [Option<Seg>; MAX_SEGS],
    /// Index of the segment the log appends to.
    active: u8,
    /// The highest LSN written.
    lsn: u8,
    /// The highest LSN a group barrier acknowledged.
    acked: u8,
    manifest_written: u8,
    manifest_durable: u8,
    phase: Phase,
    run: Run,
}

macro_rules! event_enum {
    ($name:ident { $($variant:ident),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        enum $name {
            $($variant,)+
        }

        impl $name {
            const ALL: &'static [Self] = &[$(Self::$variant,)+];
        }
    };
}

event_enum!(CrashEvent {
    Append,
    Barrier,
    RotateBarrier,
    RotateRelaxed,
    RotateKilled,
    Pin,
    PublishWrite,
    PublishDirSync,
    Recycle,
    WalDirSync,
    PowerLoss,
    Restart,
});

impl CrashModel {
    fn new(defect: Defect) -> Self {
        let first = Seg {
            first: 1,
            written: 0,
            durable: 0,
            created_durable: true,
            magic_durable: true,
            entry: Entry::Present,
        };
        Self {
            defect,
            segs: [Some(first), None, None],
            active: 0,
            lsn: 0,
            acked: 0,
            manifest_written: 0,
            manifest_durable: 0,
            phase: Phase::Idle,
            run: Run::Running,
        }
    }

    fn active_seg(&mut self) -> &mut Seg {
        self.segs[usize::from(self.active)]
            .as_mut()
            .expect("the active segment exists")
    }

    fn active_is_empty(&self) -> bool {
        self.segs[usize::from(self.active)].is_some_and(|s| s.written < s.first)
    }

    fn segments(&self) -> impl Iterator<Item = &Seg> {
        self.segs.iter().flatten()
    }

    /// The rotation shared by both modes; `barrier` says whether it syncs the
    /// closed segment and the new segment's magic.
    fn rotate(&mut self, barrier: bool) -> Result<(), Disabled> {
        let next = usize::from(self.active) + 1;
        if self.run != Run::Running || self.active_is_empty() || next >= MAX_SEGS {
            return Err(Disabled);
        }
        let lsn = self.lsn;
        if barrier {
            self.cover_every_segment();
        }
        self.segs[next] = Some(Seg {
            first: lsn + 1,
            written: lsn,
            durable: lsn,
            created_durable: barrier,
            magic_durable: barrier,
            entry: Entry::Present,
        });
        self.active = next as u8;
        Ok(())
    }

    /// A barrier: every segment's written bytes, entry and magic become
    /// durable, the earlier ones before the active one (ADR-1011).
    fn cover_every_segment(&mut self) {
        let only_active = self.defect == Defect::BarrierCoversOnlyActive;
        let active = usize::from(self.active);
        for (i, seg) in self.segs.iter_mut().enumerate() {
            let Some(seg) = seg else { continue };
            if only_active && i != active {
                continue;
            }
            seg.durable = seg.written;
            seg.created_durable = true;
            seg.magic_durable = true;
        }
    }

    /// The power-loss image: nothing unsynced survives, a removal that was
    /// not synced comes back.
    fn lose_power(&mut self) {
        for slot in &mut self.segs {
            *slot = match *slot {
                Some(s) if s.entry == Entry::Gone => Some(s),
                Some(s) if !s.created_durable => None,
                Some(mut s) => {
                    s.written = s.durable;
                    s.entry = Entry::Present;
                    Some(s)
                }
                None => None,
            };
        }
        self.manifest_written = self.manifest_durable;
        self.phase = Phase::Idle;
        self.run = Run::Lost;
    }

    /// Whether recovery from this image finds LSN `lsn`: the durable
    /// checkpoint covers it, or a surviving segment holds it.
    fn recovers(&self, lsn: u8) -> bool {
        lsn <= self.manifest_durable
            || self
                .segments()
                .any(|s| s.entry == Entry::Present && s.holds(lsn))
    }

    /// The highest LSN the image recovers.
    fn recovered_top(&self) -> u8 {
        (1..=MAX_LSN)
            .rev()
            .find(|l| self.recovers(*l))
            .unwrap_or(self.manifest_durable)
    }

    /// A restart: recovery opens the log over what is on disk.
    fn restart(&mut self) {
        if self.run == Run::Lost {
            let top = self.recovered_top();
            let mut kept: Vec<Seg> = self
                .segments()
                .filter(|s| s.entry == Entry::Present)
                .copied()
                .collect();
            if kept.is_empty() {
                kept.push(Seg {
                    first: top + 1,
                    written: top,
                    durable: top,
                    created_durable: true,
                    magic_durable: true,
                    entry: Entry::Present,
                });
            }
            // The engine opens over a segment shorter than the magic (it holds
            // nothing acknowledged: acknowledging syncs the file): a highest
            // one gets its magic back, a closed one is skipped.
            let last = kept.len() - 1;
            let mut index = 0;
            kept.retain(|s| {
                index += 1;
                s.magic_durable || index == last + 1
            });
            let last = kept
                .last_mut()
                .expect("kept holds at least the highest segment");
            last.magic_durable = true;
            // An empty highest segment continues the log where recovery
            // found it: appends there start at the recovered top, whatever
            // LSN the segment was opened to hold before the loss.
            if last.written < last.first {
                last.first = top + 1;
                last.written = top;
                last.durable = top;
            }
            self.segs = [None; MAX_SEGS];
            for (slot, seg) in self.segs.iter_mut().zip(&kept) {
                *slot = Some(*seg);
            }
            self.active = (kept.len() - 1) as u8;
            self.lsn = top;
            self.acked = top;
        }
        self.run = Run::Running;
        self.phase = Phase::Idle;
        // The open cannot know what the previous process barriered, so the
        // adopted segment is owed a barrier like any other (ADR-1011): the
        // model's barrier covers every segment, so no flag is kept.
    }
}

impl Machine for CrashModel {
    type Event = CrashEvent;
    type Output = ();

    fn step(&mut self, event: Self::Event, _: &mut Vec<()>) -> Result<(), Disabled> {
        let running = self.run == Run::Running;
        match event {
            CrashEvent::Restart => {
                self.restart();
                Ok(())
            }
            _ if !running => Err(Disabled),
            CrashEvent::Append if self.lsn < MAX_LSN => {
                self.lsn += 1;
                let lsn = self.lsn;
                let seg = self.active_seg();
                seg.written = lsn;
                Ok(())
            }
            CrashEvent::Barrier => {
                let lsn = self.lsn;
                // The group flush barriers unconditionally (`BarrierMode::Always`)
                // and covers every earlier unsynced segment first.
                self.cover_every_segment();
                self.acked = lsn;
                Ok(())
            }
            CrashEvent::RotateBarrier => self.rotate(true),
            CrashEvent::RotateKilled => {
                // The process dies after the new segment's magic is written
                // and before it is synced; the closed segment was synced.
                self.rotate(true)?;
                let seg = self.active_seg();
                seg.created_durable = false;
                seg.magic_durable = false;
                self.run = Run::Killed;
                Ok(())
            }
            CrashEvent::RotateRelaxed => self.rotate(false),
            CrashEvent::Pin
                if self.phase == Phase::Idle
                    && self.active_is_empty()
                    && self.lsn > self.manifest_written =>
            {
                self.phase = Phase::Pinned(self.lsn);
                Ok(())
            }
            CrashEvent::PublishWrite => match self.phase {
                Phase::Pinned(l) => {
                    self.manifest_written = l;
                    self.phase = Phase::Written(l);
                    Ok(())
                }
                _ => Err(Disabled),
            },
            CrashEvent::PublishDirSync => match self.phase {
                Phase::Written(l) => {
                    self.manifest_durable = l;
                    self.phase = Phase::Durable(l);
                    Ok(())
                }
                _ => Err(Disabled),
            },
            CrashEvent::Recycle => {
                let covered = match self.phase {
                    Phase::Durable(l) => l,
                    Phase::Written(l) if self.defect == Defect::RecycleBeforeDurable => l,
                    _ => return Err(Disabled),
                };
                let active = usize::from(self.active);
                for (i, slot) in self.segs.iter_mut().enumerate() {
                    if let Some(s) = slot {
                        if i < active && s.entry == Entry::Present && s.written <= covered {
                            s.entry = Entry::RemovalPending;
                        }
                    }
                }
                self.phase = Phase::Idle;
                Ok(())
            }
            CrashEvent::WalDirSync => {
                for s in self.segs.iter_mut().flatten() {
                    s.created_durable = true;
                    if s.entry == Entry::RemovalPending {
                        s.entry = Entry::Gone;
                    }
                }
                Ok(())
            }
            CrashEvent::PowerLoss => {
                self.lose_power();
                Ok(())
            }
            _ => Err(Disabled),
        }
    }

    fn invariant(&self) -> Result<(), &'static str> {
        // INV-DUR-3(1): a removal started only under a durable publication.
        if self
            .segments()
            .any(|s| s.entry != Entry::Present && s.written > self.manifest_durable)
        {
            return Err("RecycleBeforeDurablePublication");
        }
        if self.run == Run::Lost {
            // INV-DUR-3(3): the image recovers a prefix of commit order.
            let top = self.recovered_top();
            if (1..=top).any(|l| !self.recovers(l)) {
                return Err("SuffixHole");
            }
            // INV-DUR-1 (full): an acknowledged commit survives.
            if self.acked > top {
                return Err("BarrieredCommitLost");
            }
        }
        Ok(())
    }
}

impl Explore for CrashModel {
    fn events(&self, out: &mut Vec<Self::Event>) {
        out.extend_from_slice(CrashEvent::ALL);
    }

    fn quiet(&self) -> Result<(), &'static str> {
        Ok(())
    }
}

/// The violation a check of `defects` reaches, with its events, if any.
fn violation(defect: Defect) -> Option<(&'static str, Vec<CrashEvent>)> {
    match kla::checker(CrashModel::new(defect)).exact().check() {
        Ok(_) => None,
        Err(Error::Violation(v)) => Some((v.rule, v.trace.events)),
        Err(other) => panic!("the crash model did not finish: {other:?}"),
    }
}

#[test]
fn the_fixed_protocol_is_safe_and_reports_its_size() {
    let stats = kla::checker(CrashModel::new(Defect::None))
        .exact()
        .check()
        .expect("the fixed protocol keeps INV-DUR-1, INV-DUR-3(1) and INV-DUR-3(3)");
    // Pinned so a change to the model's reach is a visible edit; the count is
    // deterministic (the checker is exact and single-threaded here).
    assert_eq!(stats.distinct, EXPECTED_DISTINCT_STATES, "{stats:?}");
}

/// The state count of the fixed protocol (see the test above).
const EXPECTED_DISTINCT_STATES: usize = 8480;

#[test]
fn recycling_before_the_manifest_is_durable_is_caught() {
    let (rule, events) =
        violation(Defect::RecycleBeforeDurable).expect("the negative control fails");
    assert_eq!(rule, "RecycleBeforeDurablePublication");
    assert!(events.contains(&CrashEvent::Recycle), "{events:?}");
}

fn native_vfs_wal() -> (tempfile::TempDir, Arc<NativeVfs>, Wal) {
    let dir = tempfile::tempdir().unwrap();
    let vfs = Arc::new(NativeVfs::new(dir.path()));
    let wal = Wal::open(Arc::<NativeVfs>::clone(&vfs), "", 0).unwrap();
    (dir, vfs, wal)
}

#[test]
fn a_barrier_that_skips_the_earlier_segments_is_caught() {
    // The engine before ADR-1011: the model finds the hole the fix closed.
    let (rule, events) =
        violation(Defect::BarrierCoversOnlyActive).expect("the negative control fails");
    assert!(
        rule == "SuffixHole" || rule == "BarrieredCommitLost",
        "{rule}"
    );
    assert!(
        events.contains(&CrashEvent::RotateRelaxed) || events.contains(&CrashEvent::Restart),
        "{events:?}"
    );
}

/// Open a log over three segments with `shorten` applied to the file at
/// that position (in name order), and say whether the open failed.
fn open_fails_with_a_sub_magic_segment(position: usize) -> bool {
    let (dir, vfs, mut wal) = native_vfs_wal();
    wal.append_record(1, &[]).unwrap();
    wal.rotate().unwrap();
    wal.append_record(2, &[]).unwrap();
    wal.rotate().unwrap();
    drop(wal);
    let mut segments: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    segments.sort();
    assert_eq!(segments.len(), 3, "{segments:?}");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&segments[position])
        .unwrap()
        .set_len(1)
        .unwrap();
    Wal::open(vfs, "", 0).is_err()
}

#[test]
fn conformance_open_skips_a_non_highest_segment_shorter_than_the_magic() {
    assert!(
        !open_fails_with_a_sub_magic_segment(1),
        "recovery refuses a non-highest sub-magic segment again: the model's restart must \
         refuse it (an INV-DUR-1 `OpenRefused` outcome)"
    );
    assert!(
        !open_fails_with_a_sub_magic_segment(2),
        "recovery now refuses a sub-magic highest segment: the model's restart must follow"
    );
}
