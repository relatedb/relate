//! The column gather: one property key from a slice of records into a
//! typed fixed-width column, a validity bitmap and a side list of the
//! rows that are not valid.
//!
//! The decode loop has no data-dependent branch: every slot is decoded as
//! if it held the column's type, the result is masked by a validity bit
//! computed from the tag with arithmetic, and the row's index is appended
//! to the side list by advancing a length, not by an `if`. A row without
//! the key, or holding another type, is thereby reported (bit clear, index
//! in the side list) and its value is zero; the caller answers it from
//! the general evaluator.

use super::view::Slot;
use super::{TAG_FALSE, TAG_FLOAT, TAG_INT, TAG_TRUE};
use crate::adjacency::bitpack::unzigzag;

/// A column element type decoded straight from a [`Slot`].
pub(crate) trait Fixed: Copy + Default {
    /// The decoded value (zero when the slot is not this type) and its
    /// validity, as `1` or `0`.
    fn decode(slot: &Slot<'_>) -> (Self, u64);
}

/// The longest varint of a `u64`.
const VARINT_MAX: usize = 10;

impl Fixed for i64 {
    fn decode(slot: &Slot<'_>) -> (Self, u64) {
        let mut buf = [0u8; VARINT_MAX];
        let n = slot.payload.len().min(VARINT_MAX);
        buf[..n].copy_from_slice(&slot.payload[..n]);
        // Fold the continuation bytes without exiting early: `live` stays
        // all ones up to and including the terminating byte, then zero.
        let (mut z, mut live) = (0u64, u64::MAX);
        for (i, &b) in buf.iter().enumerate() {
            z |= (u64::from(b & 0x7f) << (7 * i)) & live;
            live &= 0u64.wrapping_sub(u64::from(b >> 7));
        }
        let ok = u64::from(slot.tag == TAG_INT);
        let value = unzigzag(z);
        (value & 0i64.wrapping_sub(ok as i64), ok)
    }
}

impl Fixed for f64 {
    fn decode(slot: &Slot<'_>) -> (Self, u64) {
        let mut buf = [0u8; 8];
        let n = slot.payload.len().min(8);
        buf[..n].copy_from_slice(&slot.payload[..n]);
        let ok = u64::from(slot.tag == TAG_FLOAT);
        let bits = u64::from_le_bytes(buf) & 0u64.wrapping_sub(ok);
        (f64::from_bits(bits), ok)
    }
}

impl Fixed for bool {
    fn decode(slot: &Slot<'_>) -> (Self, u64) {
        let is_true = slot.tag == TAG_TRUE;
        (is_true, u64::from(is_true | (slot.tag == TAG_FALSE)))
    }
}

/// A gathered column: `values[i]` is meaningful only where bit `i` of the
/// validity bitmap is set; every other row's index is in `misses`, in
/// ascending order.
pub(crate) struct Gathered<T> {
    pub(crate) values: Vec<T>,
    valid: Vec<u64>,
    pub(crate) misses: Vec<usize>,
}

impl<T> Gathered<T> {
    pub(crate) fn is_valid(&self, i: usize) -> bool {
        self.valid[i / 64] >> (i % 64) & 1 == 1
    }
}

/// Decode `slots` (one per row; [`Slot::ABSENT`] for a row without the
/// key) into a column of `T`.
pub(crate) fn gather<'a, T: Fixed>(slots: impl ExactSizeIterator<Item = Slot<'a>>) -> Gathered<T> {
    let mut values = vec![T::default(); slots.len()];
    let mut valid = vec![0u64; slots.len().div_ceil(64)];
    let mut misses = vec![0usize; slots.len()];
    let mut missed = 0;
    for (i, ref slot) in slots.enumerate() {
        let (value, ok) = T::decode(slot);
        values[i] = value;
        valid[i / 64] |= ok << (i % 64);
        misses[missed] = i;
        missed += (ok ^ 1) as usize;
    }
    misses.truncate(missed);
    Gathered {
        values,
        valid,
        misses,
    }
}
