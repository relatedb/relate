use std::sync::Arc;

use relate_core::{Error, Result};

use crate::vfs::{Vfs, VfsFile};

use super::{SegmentMagic, WalCursor};

const POISONED_ERR: &str = "uncertain WAL outcome; close and reopen";
const READ_ONLY_ERR: &str = "database is read-only";
const RELEASED_HISTORY_ERR: &str = "the WAL source was released (an ephemeral open): the record \
    history below the loaded LSN left with it";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ClosedSegment {
    pub(super) seg_id: u32,
    pub(super) max_lsn: u64,
    pub(super) commit_ts: u64,
}

pub(super) struct WalSource {
    pub(super) vfs: Arc<dyn Vfs>,
    pub(super) prefix: String,
    pub(super) closed: Vec<ClosedSegment>,
    pub(super) page_hint: Option<WalCursor>,
}

impl WalSource {
    pub(super) fn new(vfs: Arc<dyn Vfs>, prefix: &str, closed: Vec<ClosedSegment>) -> Self {
        Self {
            vfs,
            prefix: prefix.to_string(),
            closed,
            page_hint: None,
        }
    }
}

pub(super) struct WritableSegment {
    pub(super) file: Box<dyn VfsFile>,
    pub(super) active_magic: SegmentMagic,
    pub(super) synced: bool,
    pub(super) dir_synced: bool,
}

pub(super) enum WritableHealth {
    Active(WritableSegment),
    Poisoned,
}

pub(super) struct WritableWal {
    pub(super) source: WalSource,
    pub(super) seg_id: u32,
    pub(super) health: WritableHealth,
}

impl WritableWal {
    pub(super) fn poison(&mut self) {
        self.health = WritableHealth::Poisoned;
    }

    pub(super) fn with_active<T>(
        &mut self,
        f: impl FnOnce(&mut WritableSegment) -> Result<T>,
    ) -> Result<T> {
        match &mut self.health {
            WritableHealth::Active(seg) => match f(seg) {
                Ok(val) => Ok(val),
                Err(err) => {
                    self.poison();
                    Err(err)
                }
            },
            WritableHealth::Poisoned => Err(WalState::poisoned_error()),
        }
    }

    pub(super) fn install_segment(
        &mut self,
        next_id: u32,
        next_file: Box<dyn VfsFile>,
        magic: SegmentMagic,
        dir_synced: bool,
    ) -> Result<()> {
        let durable = self.source.vfs.durable();
        match &mut self.health {
            WritableHealth::Active(seg) => {
                drop(std::mem::replace(&mut seg.file, next_file));
                seg.active_magic = magic;
                if durable {
                    seg.synced = false;
                }
                seg.dir_synced = dir_synced || !durable;
                self.seg_id = next_id;
                Ok(())
            }
            WritableHealth::Poisoned => Err(WalState::poisoned_error()),
        }
    }

    pub(super) fn sync_active(&mut self) -> Result<()> {
        let durable = self.source.vfs.durable();
        if !durable {
            if let WritableHealth::Active(seg) = &mut self.health {
                seg.synced = true;
                seg.dir_synced = true;
            }
            return Ok(());
        }
        let prefix = self.source.prefix.clone();
        let seg_id = self.seg_id;
        let vfs = Arc::clone(&self.source.vfs);
        self.with_active(|seg| {
            seg.file.durability_barrier()?;
            seg.synced = true;
            if !seg.dir_synced {
                let path = super::scan::segment_path(&prefix, seg_id);
                vfs.sync_dir(crate::vfs::virt_parent(&path).unwrap_or(""))?;
                seg.dir_synced = true;
            }
            Ok(())
        })
    }

    pub(super) fn barrier_active_if_needed(&mut self) -> Result<bool> {
        let durable = self.source.vfs.durable();
        if !durable {
            return Ok(false);
        }
        let prefix = self.source.prefix.clone();
        let seg_id = self.seg_id;
        let vfs = Arc::clone(&self.source.vfs);
        self.with_active(|seg| {
            let mut issued = false;
            if !seg.synced {
                seg.file.durability_barrier()?;
                seg.synced = true;
                issued = true;
            }
            if !seg.dir_synced {
                let path = super::scan::segment_path(&prefix, seg_id);
                vfs.sync_dir(crate::vfs::virt_parent(&path).unwrap_or(""))?;
                seg.dir_synced = true;
                issued = true;
            }
            Ok(issued)
        })
    }

    pub(super) fn recycle(&mut self, checkpoint_lsn: u64) -> Result<()> {
        let (dead, live): (Vec<_>, Vec<_>) = self
            .source
            .closed
            .iter()
            .copied()
            .partition(|seg| seg.max_lsn <= checkpoint_lsn);
        for seg in dead {
            let path = super::scan::segment_path(&self.source.prefix, seg.seg_id);
            if let Err(e) = self.source.vfs.remove_file(&path) {
                self.poison();
                return Err(e);
            }
        }
        self.source.closed = live;
        let seg_id = self.seg_id;
        let closed = &self.source.closed;
        self.source.page_hint = self
            .source
            .page_hint
            .filter(|c| c.seg_id == seg_id || closed.iter().any(|seg| seg.seg_id == c.seg_id));
        Ok(())
    }
}

pub(super) struct ReadOnlyWal {
    pub(super) source: WalSource,
    pub(super) follow_cursor: Option<WalCursor>,
}

pub(super) enum WalState {
    Writable(WritableWal),
    ReadOnly(ReadOnlyWal),
    Released,
}

pub(super) enum FollowSource<'a> {
    Live {
        source: &'a WalSource,
        cursor: Option<WalCursor>,
    },
    Released,
}

impl WalState {
    pub(super) fn follow_source(&self) -> Result<FollowSource<'_>> {
        match self {
            Self::Writable(_) => Err(Error::storage("follow poll requires a read-only WAL")),
            Self::Released => Ok(FollowSource::Released),
            Self::ReadOnly(ro) => Ok(FollowSource::Live {
                source: &ro.source,
                cursor: ro.follow_cursor,
            }),
        }
    }

    pub(super) fn poisoned_error() -> Error {
        Error::storage(POISONED_ERR)
    }

    pub(super) fn read_only_error() -> Error {
        Error::storage(READ_ONLY_ERR)
    }

    pub(super) fn released_history_error() -> Error {
        Error::storage(RELEASED_HISTORY_ERR)
    }

    pub(super) fn writable_active(&self) -> Result<&WritableSegment> {
        match self {
            Self::Writable(WritableWal {
                health: WritableHealth::Active(seg),
                ..
            }) => Ok(seg),
            Self::Writable(WritableWal {
                health: WritableHealth::Poisoned,
                ..
            }) => Err(Self::poisoned_error()),
            Self::ReadOnly(_) | Self::Released => Err(Self::read_only_error()),
        }
    }

    pub(super) fn active_writable_mut(&mut self) -> Result<&mut WritableWal> {
        match self {
            Self::Writable(w) => match w.health {
                WritableHealth::Active(_) => Ok(w),
                WritableHealth::Poisoned => Err(Self::poisoned_error()),
            },
            Self::ReadOnly(_) | Self::Released => Err(Self::read_only_error()),
        }
    }

    pub(super) fn source(&self) -> Result<&WalSource> {
        match self {
            Self::Writable(w) => Ok(&w.source),
            Self::ReadOnly(ro) => Ok(&ro.source),
            Self::Released => Err(Self::released_history_error()),
        }
    }

    pub(super) fn live_inventory_mut(&mut self) -> Result<(&mut WalSource, Option<u32>)> {
        match self {
            Self::Writable(w) => Ok((&mut w.source, Some(w.seg_id))),
            Self::ReadOnly(ro) => Ok((&mut ro.source, ro.follow_cursor.map(|c| c.seg_id))),
            Self::Released => Err(Self::released_history_error()),
        }
    }

    pub(super) fn closed(&self) -> &[ClosedSegment] {
        match self {
            Self::Writable(w) => &w.source.closed,
            Self::ReadOnly(ro) => &ro.source.closed,
            Self::Released => &[],
        }
    }

    pub(super) fn release(&mut self) -> Result<()> {
        match self {
            Self::Writable(_) => Err(Error::storage(
                "only a read-only WAL can release its source (an appender needs it)",
            )),
            Self::ReadOnly(_) | Self::Released => {
                *self = Self::Released;
                Ok(())
            }
        }
    }

    pub(super) fn commit_follow_cursor(&mut self, cursor: WalCursor) -> Result<(u64, u64)> {
        match self {
            Self::ReadOnly(ro) => {
                ro.follow_cursor = Some(cursor);
                Ok((cursor.lsn, cursor.commit_ts))
            }
            Self::Writable(_) | Self::Released => Err(Error::storage(
                "follow cursor commit requires a read-only WAL",
            )),
        }
    }

    fn active_synced(&self) -> Option<(bool, bool)> {
        match self {
            Self::Writable(WritableWal {
                source,
                health: WritableHealth::Active(seg),
                ..
            }) => Some((source.vfs.durable(), seg.synced && seg.dir_synced)),
            Self::Writable(WritableWal {
                health: WritableHealth::Poisoned,
                ..
            })
            | Self::ReadOnly(_)
            | Self::Released => None,
        }
    }

    pub(super) fn needs_sync(&self) -> bool {
        matches!(self.active_synced(), Some((true, false)))
    }

    #[cfg(test)]
    pub(super) fn active_magic(&self) -> Option<SegmentMagic> {
        match self {
            Self::Writable(WritableWal {
                health: WritableHealth::Active(seg),
                ..
            }) => Some(seg.active_magic),
            Self::Writable(WritableWal {
                health: WritableHealth::Poisoned,
                ..
            })
            | Self::ReadOnly(_)
            | Self::Released => None,
        }
    }

    #[cfg(test)]
    pub(super) fn active_seg_id(&self) -> Option<u32> {
        match self {
            Self::Writable(w) => Some(w.seg_id),
            Self::ReadOnly(ro) => ro.follow_cursor.map(|c| c.seg_id),
            Self::Released => None,
        }
    }

    #[cfg(test)]
    pub(super) fn follow_cursor(&self) -> Option<WalCursor> {
        match self {
            Self::ReadOnly(ro) => ro.follow_cursor,
            Self::Writable(_) | Self::Released => None,
        }
    }

    #[cfg(test)]
    pub(super) fn is_synced(&self) -> bool {
        matches!(self.active_synced(), Some((_, true)))
    }

    #[cfg(test)]
    pub(super) fn set_page_hint(&mut self, hint: Option<WalCursor>) {
        match self {
            Self::Writable(w) => w.source.page_hint = hint,
            Self::ReadOnly(ro) => ro.source.page_hint = hint,
            Self::Released => {}
        }
    }
}
