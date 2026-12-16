//! The read-only follower's segment walk: the verdict a poll reaches over
//! the segment inventory and the cursor it rests at. The segment policies it
//! applies (framing, torn-header tolerance, limited reads) stay in
//! [`super::scan`], shared with writable recovery.

use relate_core::Result;

use crate::vfs::Vfs;

use super::scan::{is_torn_short_magic, read_seg_limited, segment_path, ScanWindow, SegSource};
use super::{WalCursor, WalRecord, MAGIC};

/// The verdict of a read-only follower's segment walk: the records it may
/// replay in order and the cursor the next poll resumes from, the resting
/// position when nothing was deliverable, or the gap verdict that asks the
/// caller to reload from the snapshot.
pub(super) enum FollowOutcome {
    /// Consecutive records after the follower's position; `next` is only a
    /// proposal: the caller commits it through `commit_follow_cursor` once
    /// the records are applied.
    Records {
        records: Vec<WalRecord>,
        next: WalCursor,
    },
    /// Nothing to deliver. `next` is the follower's resting position — the
    /// cursor the walk started from when that cursor was live, the active
    /// segment's end otherwise (never under the magic) — for the handle to
    /// store through its one cursor-store path.
    Idle { next: WalCursor },
    /// A segment the cursor still needs is gone, or the active segment
    /// shrank under it: the caller reloads from the snapshot.
    Gap,
}

/// The read-only follower's segment walk, in the module that owns every
/// other segment policy (the header's "shared by writable recovery and
/// read-only follow"). The walk owns every verdict about the cursor's
/// position: a gone segment, a shrunk one and a hole in the LSNs are `Gap`
/// here, and an empty segment inventory is `Gap` unless the cursor rests at
/// the checkpoint, where it is an empty log and idle (ADR-0884) — never
/// preconditions on the caller.
/// The cursor is the follower's whole position — the walk seeds its
/// expectations from it. Three steps: the shrink verdict, the segment walk,
/// the idle anchor.
pub(super) fn follow_walk(
    vfs: &dyn Vfs,
    prefix: &str,
    ids: &[u32],
    cursor: WalCursor,
    checkpoint_lsn: u64,
) -> Result<FollowOutcome> {
    let (Some(&first_id), Some(&active_id)) = (ids.first(), ids.last()) else {
        // An empty inventory is an empty log (idle) only for a follower
        // resting exactly at the checkpoint (ADR-0884); anywhere else the
        // segments it needed are gone.
        return Ok(if cursor.lsn == checkpoint_lsn {
            FollowOutcome::Idle { next: cursor }
        } else {
            FollowOutcome::Gap
        });
    };
    let cursor_live = ids.contains(&cursor.seg_id);
    if cursor_live && follow_cursor_shrank(vfs, prefix, active_id, cursor)? {
        return Ok(FollowOutcome::Gap);
    }
    let start_seg = if cursor_live { cursor.seg_id } else { first_id };
    walk_follow_segments(vfs, prefix, ids, start_seg, active_id, cursor, cursor_live)
}

/// The shrink verdict for a live cursor: the segment is shorter than the
/// offset the cursor holds in it.
fn follow_cursor_shrank(
    vfs: &dyn Vfs,
    prefix: &str,
    active_id: u32,
    cursor: WalCursor,
) -> Result<bool> {
    let len = vfs.metadata(&segment_path(prefix, cursor.seg_id))?.len;
    // A highest segment shorter than its magic is a rotate in progress or
    // one that crashed. The read-only open skipped it with a cursor at
    // `MAGIC.len()`; that is not a shrink.
    let short_active = cursor.seg_id == active_id && len < MAGIC.len() as u64;
    Ok(len < cursor.offset && !(short_active && cursor.offset == MAGIC.len() as u64))
}

/// Read every segment from `start_seg` on, applying the consecutive-LSN rule
/// that turns a hole into a `Gap` and the torn-header tolerance shared with
/// the read-only open; the verdict is the walk's [`FollowOutcome`], with an
/// idle poll resting at [`idle_anchor`].
fn walk_follow_segments(
    vfs: &dyn Vfs,
    prefix: &str,
    ids: &[u32],
    start_seg: u32,
    active_id: u32,
    cursor: WalCursor,
    cursor_live: bool,
) -> Result<FollowOutcome> {
    let mut caught: Option<(Vec<WalRecord>, WalCursor)> = None;
    let mut last_ts = cursor.commit_ts;
    let mut expect = cursor.lsn.saturating_add(1);
    for seg in ids.iter().copied().filter(|id| *id >= start_seg) {
        let path = segment_path(prefix, seg);
        let active = active_id == seg;
        // Mirror the read-only open: a highest segment whose whole
        // contents are a torn magic prefix has no frames — the writer
        // completes it, the follower reads it on a later poll. Any other
        // short header is corruption and fails the scan below.
        if active && is_torn_short_magic(vfs, &path)? {
            continue;
        }
        // A segment equal to the cursor's is by construction one of `ids`,
        // so this arm implies the cursor was live and its offset stands.
        let start = if seg == cursor.seg_id {
            cursor.offset
        } else {
            0
        };
        let (recs, end) = read_seg_limited(
            vfs,
            &path,
            start,
            ScanWindow {
                from_lsn: cursor.lsn,
                limit: usize::MAX,
                last_ts: &mut last_ts,
            },
            SegSource { id: seg, active },
        )?;
        for rec in &recs {
            if rec.lsn != expect {
                return Ok(FollowOutcome::Gap);
            }
            expect = expect.saturating_add(1);
        }
        if let Some(hint) = end {
            let (records, next) = caught.get_or_insert_with(|| (Vec::new(), hint));
            records.extend(recs);
            *next = hint;
        }
    }
    match caught {
        Some((records, next)) => Ok(FollowOutcome::Records { records, next }),
        None => Ok(FollowOutcome::Idle {
            next: idle_anchor(vfs, prefix, active_id, cursor, cursor_live)?,
        }),
    }
}

/// The resting position of an idle poll: the walk's own cursor when it was
/// live, else the active segment's end (never under the magic).
fn idle_anchor(
    vfs: &dyn Vfs,
    prefix: &str,
    active_id: u32,
    cursor: WalCursor,
    cursor_live: bool,
) -> Result<WalCursor> {
    if cursor_live {
        return Ok(cursor);
    }
    let len = vfs.metadata(&segment_path(prefix, active_id))?.len;
    Ok(WalCursor {
        lsn: cursor.lsn,
        seg_id: active_id,
        offset: len.max(MAGIC.len() as u64),
        commit_ts: cursor.commit_ts,
    })
}
