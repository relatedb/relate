//! Paged placement policy and span tracking for [`IdVec`](crate::graph::id_vec::IdVec)
//! (ADR-1024): fixed-size 1,024-slot pages under a bounded directory, freeing
//! empty pages immediately while falling back to the overflow side map past
//! [`ID_MAX_PAGED_IDS`].

use std::collections::HashMap;

use super::id_vec_bytes;

/// Log2 of slots per `IdVec` page (`2^10 = 1024`).
pub(crate) const ID_PAGE_SHIFT: u32 = 10;
/// Number of slots in one `IdVec` page. Power of two so `dense_reserved(ID_PAGE_SIZE)`
/// carries zero slack on full pages.
pub(crate) const ID_PAGE_SIZE: usize = 1 << ID_PAGE_SHIFT;
/// Low-bit mask selecting the slot index within a page.
pub(crate) const ID_PAGE_MASK: usize = ID_PAGE_SIZE - 1;
/// Maximum number of pages in an `IdVec` directory (`65,536` pages = `67,108,864`
/// IDs, capping the directory at 2 MiB per store). IDs at or above
/// [`ID_MAX_PAGED_IDS`] fall back to the overflow side map (ADR-0086).
pub(crate) const ID_MAX_DIR_PAGES: usize = 1 << 16;
/// First ID index routed to the overflow side map instead of the page directory.
pub(crate) const ID_MAX_PAGED_IDS: usize = ID_MAX_DIR_PAGES * ID_PAGE_SIZE;

/// Split a non-negative dense index into `(page_idx, slot_idx)` when it fits
/// inside the bounded page directory.
#[inline]
pub(crate) const fn id_page_coords(idx: usize) -> Option<(usize, usize)> {
    if idx < ID_MAX_PAGED_IDS {
        Some((idx >> ID_PAGE_SHIFT, idx & ID_PAGE_MASK))
    } else {
        None
    }
}

/// Compact `Copy` advance seed for one paged `IdVec` store across a group
/// admission walk: the directory length and the highest page's slot length.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PagedSpan {
    pub(crate) dir_len: usize,
    pub(crate) tail_len: usize,
}

/// Placement outcome for one ID against a paged `IdVec` store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PagedPlacement {
    /// Both the directory and the target page already cover `idx`.
    Inside,
    /// Directory and/or target page grew to cover `idx`; `bytes` is the exact
    /// reserved byte delta across both.
    Grew {
        dir_len: usize,
        page_idx: usize,
        page_len: usize,
        bytes: u64,
    },
    /// `idx` exceeds [`ID_MAX_PAGED_IDS`] and lives in the overflow side map.
    SideEntry,
}

impl PagedPlacement {
    /// Classify `idx` against a paged store whose directory has length `dir_len`
    /// and whose target page currently has length `current_page_len`.
    pub(crate) fn classify(
        dir_len: usize,
        current_page_len: usize,
        idx: usize,
        dir_stride: u64,
        slot_stride: u64,
    ) -> Self {
        let Some((page_idx, slot_idx)) = id_page_coords(idx) else {
            return Self::SideEntry;
        };
        let need_dir = page_idx + 1;
        let need_page = slot_idx + 1;
        if need_dir <= dir_len && need_page <= current_page_len {
            return Self::Inside;
        }
        let next_dir = dir_len.max(need_dir);
        let next_page = current_page_len.max(need_page);
        let dir_growth =
            id_vec_bytes(next_dir, dir_stride).saturating_sub(id_vec_bytes(dir_len, dir_stride));
        let page_growth = id_vec_bytes(next_page, slot_stride)
            .saturating_sub(id_vec_bytes(current_page_len, slot_stride));
        Self::Grew {
            dir_len: next_dir,
            page_idx,
            page_len: next_page,
            bytes: dir_growth + page_growth,
        }
    }
}

/// Stateful per-batch placement tracker for one paged `IdVec` store, seeded
/// from a [`PagedSpan`] and reading committed page lengths on demand.
pub(crate) struct PagedSpanTracker<F> {
    span: PagedSpan,
    committed_page_len: F,
    batch_pages: HashMap<usize, usize>,
    dir_stride: u64,
    slot_stride: u64,
}

impl<F: Fn(usize) -> usize> PagedSpanTracker<F> {
    pub(crate) fn new(
        span: PagedSpan,
        committed_page_len: F,
        dir_stride: u64,
        slot_stride: u64,
    ) -> Self {
        Self {
            span,
            committed_page_len,
            batch_pages: HashMap::new(),
            dir_stride,
            slot_stride,
        }
    }

    fn current_page_len(&self, page_idx: usize) -> usize {
        if let Some(&len) = self.batch_pages.get(&page_idx) {
            return len;
        }
        let committed = (self.committed_page_len)(page_idx);
        if self.span.dir_len > 0 && page_idx + 1 == self.span.dir_len {
            committed.max(self.span.tail_len)
        } else {
            committed
        }
    }

    pub(crate) fn place(&mut self, id: i64) -> Option<PagedPlacement> {
        let idx = usize::try_from(id).ok()?;
        let cur_page_len = id_page_coords(idx).map_or(0, |(p, _)| self.current_page_len(p));
        let placement = PagedPlacement::classify(
            self.span.dir_len,
            cur_page_len,
            idx,
            self.dir_stride,
            self.slot_stride,
        );
        if let PagedPlacement::Grew {
            dir_len,
            page_idx,
            page_len,
            ..
        } = placement
        {
            self.batch_pages.insert(page_idx, page_len);
            if dir_len > self.span.dir_len {
                self.span.dir_len = dir_len;
                self.span.tail_len = page_len;
            } else if dir_len > 0 && page_idx + 1 == self.span.dir_len {
                self.span.tail_len = self.span.tail_len.max(page_len);
            }
        }
        Some(placement)
    }

    pub(crate) fn span(&self) -> PagedSpan {
        self.span
    }
}
