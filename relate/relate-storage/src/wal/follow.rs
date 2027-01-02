//! The read-only follower's segment walk: the verdict a poll reaches over
//! the segment inventory and the cursor it rests at.

use relate_core::Result;

use crate::vfs::Vfs;

use super::scan::{classify_segment_header, read_seg_limited, segment_path, ScanWindow, SegSource};
use super::{WalCursor, WalRecord, MAGIC};

pub(super) struct FollowContext<'a> {
    pub(super) vfs: &'a dyn Vfs,
    pub(super) prefix: &'a str,
    pub(super) ids: &'a [u32],
    pub(super) cursor: Option<WalCursor>,
    pub(super) lsn: u64,
    pub(super) last_commit_ts: u64,
    pub(super) checkpoint_lsn: u64,
    /// The most records one walk returns (ADR-0555): a long lag is caught up
    /// over successive polls, each applied and committed before the next, so
    /// the memory a catch-up holds does not depend on the backlog's length.
    pub(super) batch_limit: usize,
}

/// The records one poll delivers at most: a bounded batch, not the backlog.
pub(super) const FOLLOW_BATCH_RECORDS: usize = 1024;

pub(super) enum FollowOutcome {
    Records {
        records: Vec<WalRecord>,
        next: WalCursor,
    },
    Idle {
        next: Option<WalCursor>,
    },
    Gap,
}

struct WalkStart {
    cursor: WalCursor,
    from_live: bool,
}

impl WalkStart {
    fn live(cursor: WalCursor) -> Self {
        Self {
            cursor,
            from_live: true,
        }
    }

    fn from_segment(seg_id: u32, lsn: u64, commit_ts: u64) -> Self {
        Self {
            cursor: WalCursor {
                lsn,
                seg_id,
                offset: 0,
                commit_ts,
            },
            from_live: false,
        }
    }

    fn segment_offset(&self, seg: u32) -> u64 {
        if self.from_live && seg == self.cursor.seg_id {
            self.cursor.offset
        } else {
            0
        }
    }

    fn idle_cursor(&self, ctx: &FollowContext<'_>, active_id: u32) -> Result<WalCursor> {
        if self.from_live {
            return Ok(self.cursor);
        }
        let len = ctx.vfs.metadata(&segment_path(ctx.prefix, active_id))?.len;
        Ok(WalCursor {
            lsn: self.cursor.lsn,
            seg_id: active_id,
            offset: len.max(MAGIC.len() as u64),
            commit_ts: self.cursor.commit_ts,
        })
    }
}

pub(super) fn follow_walk(ctx: &FollowContext<'_>) -> Result<FollowOutcome> {
    let live_cursor = ctx.cursor.filter(|c| ctx.ids.contains(&c.seg_id));
    if live_cursor.is_none() && ctx.lsn < ctx.checkpoint_lsn {
        return Ok(FollowOutcome::Gap);
    }
    let (Some(&first_id), Some(&active_id)) = (ctx.ids.first(), ctx.ids.last()) else {
        return Ok(if ctx.lsn == ctx.checkpoint_lsn {
            FollowOutcome::Idle { next: ctx.cursor }
        } else {
            FollowOutcome::Gap
        });
    };
    let start = match live_cursor {
        Some(c) => {
            if follow_cursor_shrank(ctx, active_id, c)? {
                return Ok(FollowOutcome::Gap);
            }
            WalkStart::live(c)
        }
        None => WalkStart::from_segment(first_id, ctx.lsn, ctx.last_commit_ts),
    };
    walk_follow_segments(ctx, active_id, &start)
}

fn follow_cursor_shrank(
    ctx: &FollowContext<'_>,
    active_id: u32,
    cursor: WalCursor,
) -> Result<bool> {
    let len = ctx
        .vfs
        .metadata(&segment_path(ctx.prefix, cursor.seg_id))?
        .len;
    let short_active = cursor.seg_id == active_id && len < MAGIC.len() as u64;
    Ok(len < cursor.offset && !(short_active && cursor.offset == MAGIC.len() as u64))
}

fn walk_follow_segments(
    ctx: &FollowContext<'_>,
    active_id: u32,
    start: &WalkStart,
) -> Result<FollowOutcome> {
    let mut records: Vec<WalRecord> = Vec::new();
    let mut next: Option<WalCursor> = None;
    // When resuming from a live cursor offset, every frame we read is past
    // `start.cursor.commit_ts`. When restarting from offset 0 of the earliest
    // remaining segment (because the cursor's segment was recycled), that
    // segment may still hold already-consumed frames with `lsn <= from_lsn`
    // and `commit_ts <= start.cursor.commit_ts`: start `scan_ts` at 0 so
    // within-segment monotonicity is still checked, and verify delivered
    // frames (`lsn > from_lsn`) advance past `delivered_ts`.
    let mut scan_ts = if start.from_live {
        start.cursor.commit_ts
    } else {
        0
    };
    let mut delivered_ts = start.cursor.commit_ts;
    let from_lsn = start.cursor.lsn;
    let mut expect = from_lsn.saturating_add(1);
    for seg in ctx
        .ids
        .iter()
        .copied()
        .filter(|id| *id >= start.cursor.seg_id)
    {
        let remaining = ctx.batch_limit - records.len();
        if remaining == 0 {
            break;
        }
        let path = segment_path(ctx.prefix, seg);
        let active = active_id == seg;
        if classify_segment_header(ctx.vfs, &path)?.skips_scan(active) {
            continue;
        }
        let (recs, end) = read_seg_limited(
            ctx.vfs,
            &path,
            start.segment_offset(seg),
            ScanWindow {
                from_lsn,
                limit: remaining,
                last_ts: &mut scan_ts,
                expect_lsn: None,
            },
            SegSource { id: seg, active },
        )?;
        for rec in &recs {
            if rec.lsn != expect {
                return Ok(FollowOutcome::Gap);
            }
            if !super::commit_ts_advances(delivered_ts, rec.commit_ts) {
                return Err(relate_core::Error::storage(format!(
                    "non-increasing or unsupported WAL commit timestamp {} after {} in {path}",
                    rec.commit_ts, delivered_ts
                )));
            }
            delivered_ts = rec.commit_ts;
            expect = expect.saturating_add(1);
        }
        if let Some(hint) = end {
            records.extend(recs);
            next = Some(hint);
        }
    }
    match next {
        Some(next) => Ok(FollowOutcome::Records { records, next }),
        None if from_lsn < ctx.checkpoint_lsn => Ok(FollowOutcome::Gap),
        None => Ok(FollowOutcome::Idle {
            next: Some(start.idle_cursor(ctx, active_id)?),
        }),
    }
}
