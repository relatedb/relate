//! The read-only follower's segment walk: the verdict a poll reaches over
//! the segment inventory and the cursor it rests at.

use relate_core::Result;

use crate::vfs::Vfs;

use super::scan::{is_torn_short_magic, read_seg_limited, segment_path, ScanWindow, SegSource};
use super::{WalCursor, WalRecord, MAGIC};

pub(super) struct FollowContext<'a> {
    pub(super) vfs: &'a dyn Vfs,
    pub(super) prefix: &'a str,
    pub(super) ids: &'a [u32],
    pub(super) cursor: Option<WalCursor>,
    pub(super) lsn: u64,
    pub(super) last_commit_ts: u64,
    pub(super) checkpoint_lsn: u64,
}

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
    let mut caught: Option<(Vec<WalRecord>, WalCursor)> = None;
    let mut last_ts = start.cursor.commit_ts;
    let from_lsn = start.cursor.lsn;
    let mut expect = from_lsn.saturating_add(1);
    for seg in ctx
        .ids
        .iter()
        .copied()
        .filter(|id| *id >= start.cursor.seg_id)
    {
        let path = segment_path(ctx.prefix, seg);
        let active = active_id == seg;
        if active && is_torn_short_magic(ctx.vfs, &path)? {
            continue;
        }
        let (recs, end) = read_seg_limited(
            ctx.vfs,
            &path,
            start.segment_offset(seg),
            ScanWindow {
                from_lsn,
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
            next: Some(start.idle_cursor(ctx, active_id)?),
        }),
    }
}
