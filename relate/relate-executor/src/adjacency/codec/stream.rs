//! Zero-allocation streaming readers for the hybrid adjacency codec:
//! [`SectionCursor`] (shared by [`super::decode_section`] and the streaming
//! paths), [`for_each_chunk_id`] (skips the `ts` section completely), and
//! [`ChunkHopIter`] (parallel `ts` + `id` streaming for sealed+delta merges).

use relate_core::RelId;

use super::super::bitpack::{unzigzag, BitReader};
use super::super::Hop;
use super::{
    framed_head, section_len, split_head, take_block, ts_from_gap, ts_present, Inline, WidthReader,
    ID_BLOCK, TS_BLOCK,
};

/// A live sealed chunk's encoded stream slice (starting at the stream head,
/// possibly extending past its end) paired with its hop count from the arena
/// entry.
#[derive(Clone, Copy)]
pub(crate) struct ChunkStream<'a> {
    pub bytes: &'a [u8],
    pub hops: usize,
}

/// Stream the `RelId`s of an encoded chunk directly to `f`, skipping the
/// `ts` section and avoiding all heap allocations (no `stream_len` pre-scan).
#[inline]
pub(crate) fn for_each_chunk_id(stream: ChunkStream<'_>, mut f: impl FnMut(RelId)) {
    if stream.hops == 0 {
        return;
    }
    let (_bitmap, present, mut rest) = split_head(stream.bytes, stream.hops);
    let _ = section_len(&mut rest, present, TS_BLOCK, &mut Inline);
    let mut ids = SectionCursor::new(rest, stream.hops, ID_BLOCK);
    while let Some(id) = ids.next_val(&mut Inline, |prev, v| prev.wrapping_add(unzigzag(v))) {
        f(id);
    }
}

/// Explicit phase state machine for [`SectionCursor`].
enum CursorPhase<'a> {
    Done,
    Head {
        head: i64,
    },
    NextBlock {
        prev: i64,
    },
    Block {
        prev: i64,
        reader: BitReader<'a>,
        width: u32,
        block_rem: usize,
    },
}

impl CursorPhase<'_> {
    /// Single transition rule after finishing the head or a packed block:
    /// proceed to `NextBlock` when values remain, otherwise `Done`.
    #[inline]
    fn advance(prev: i64, rest_count: usize) -> Self {
        if rest_count > 0 {
            Self::NextBlock { prev }
        } else {
            Self::Done
        }
    }
}

/// Zero-allocation streaming cursor over one framed section (either `ts` or
/// `id`), parameterized by the caller's [`WidthReader`] so both inline-width
/// and paged-table streams share one section decoder.
pub(super) struct SectionCursor<'a> {
    rest: &'a [u8],
    rest_count: usize,
    block_size: usize,
    phase: CursorPhase<'a>,
}

impl<'a> SectionCursor<'a> {
    #[inline]
    pub(super) fn new(mut rest: &'a [u8], count: usize, block_size: usize) -> Self {
        let (phase, rest_count) = if count == 0 {
            (CursorPhase::Done, 0)
        } else {
            (
                CursorPhase::Head {
                    head: framed_head(&mut rest),
                },
                count - 1,
            )
        };
        Self {
            rest,
            rest_count,
            block_size,
            phase,
        }
    }

    #[inline]
    pub(super) fn rest(&self) -> &'a [u8] {
        self.rest
    }

    #[inline]
    pub(super) fn next_val(
        &mut self,
        widths: &mut impl WidthReader,
        step: impl FnOnce(i64, u64) -> i64,
    ) -> Option<i64> {
        match &mut self.phase {
            CursorPhase::Done => None,
            &mut CursorPhase::Head { head } => {
                self.phase = CursorPhase::advance(head, self.rest_count);
                Some(head)
            }
            &mut CursorPhase::NextBlock { prev } => {
                let take = self.rest_count.min(self.block_size);
                let (width, packed, _) = take_block(&mut self.rest, take, widths);
                let mut reader = BitReader::new(packed);
                let val = step(prev, reader.read(width));
                self.rest_count -= take;
                self.phase = if take > 1 {
                    CursorPhase::Block {
                        prev: val,
                        reader,
                        width,
                        block_rem: take - 1,
                    }
                } else {
                    CursorPhase::advance(val, self.rest_count)
                };
                Some(val)
            }
            CursorPhase::Block {
                prev,
                reader,
                width,
                block_rem,
            } => {
                let val = step(*prev, reader.read(*width));
                *prev = val;
                *block_rem -= 1;
                if *block_rem == 0 {
                    self.phase = CursorPhase::advance(val, self.rest_count);
                }
                Some(val)
            }
        }
    }
}

/// Zero-allocation streaming iterator over an inline-width encoded chunk's
/// hops in `cmp_ts_desc` order.
pub(crate) struct ChunkHopIter<'a> {
    bitmap: &'a [u8],
    idx: usize,
    ts: SectionCursor<'a>,
    id: SectionCursor<'a>,
}

impl<'a> ChunkHopIter<'a> {
    #[inline]
    pub(crate) fn new(stream: ChunkStream<'a>) -> Self {
        let (bitmap, present, mut rest) = split_head(stream.bytes, stream.hops);
        // The variable-length `ts` section precedes `id` on disk; locate `id`
        // once via `section_len` so both sections stream in parallel with 0
        // heap allocations.
        let ts = SectionCursor::new(rest, present, TS_BLOCK);
        let _ = section_len(&mut rest, present, TS_BLOCK, &mut Inline);
        let id = SectionCursor::new(rest, stream.hops, ID_BLOCK);
        Self {
            bitmap,
            idx: 0,
            ts,
            id,
        }
    }
}

impl Iterator for ChunkHopIter<'_> {
    type Item = Hop;

    #[inline]
    fn next(&mut self) -> Option<Hop> {
        let id = self
            .id
            .next_val(&mut Inline, |prev, v| prev.wrapping_add(unzigzag(v)))?;
        let i = self.idx;
        self.idx = i + 1;
        let ts = ts_present(self.bitmap, i).then(|| {
            self.ts
                .next_val(&mut Inline, ts_from_gap)
                .expect("codec: ts stream short")
        });
        Some(Hop { ts, id })
    }
}
