//! A string constant encoded once into a record's tag and payload form, so
//! an equality test against a stored slot compares bytes and decodes
//! nothing (ADR-0909): a plain string is `TAG_STR` and its length-prefixed
//! bytes, a string in a civil grammar is its fixed-width pack under the
//! pack's own tag. The encoder is deterministic (a string packs exactly
//! when it is in a grammar), so equal strings have equal encodings and the
//! byte compare is the string compare.

use super::civil;
use super::encode::put_varint;

use super::view::Slot;
use super::TAG_STR;

/// A string constant in record form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StrConst {
    tag: u8,
    payload: Box<[u8]>,
}

impl StrConst {
    pub(crate) fn new(s: &str) -> Self {
        if let Some(packed) = civil::pack(s) {
            return Self {
                tag: civil::record_tag(packed.tag),
                payload: packed.as_bytes().into(),
            };
        }
        let mut payload = Vec::with_capacity(s.len() + 2);
        put_varint(&mut payload, s.len() as u64);
        payload.extend_from_slice(s.as_bytes());
        Self {
            tag: TAG_STR,
            payload: payload.into(),
        }
    }
}

impl Slot<'_> {
    /// Whether this slot holds a string (plain or civil-packed), read off
    /// the tag.
    #[inline]
    pub(crate) fn is_string(&self) -> bool {
        self.tag == TAG_STR || civil::civil_tag(self.tag).is_some()
    }

    /// Whether this slot holds exactly the string `c` encodes. Compares the
    /// tag and the payload bytes; nothing is decoded or allocated.
    #[inline]
    pub(crate) fn eq_str_const(&self, c: &StrConst) -> bool {
        self.tag == c.tag && self.payload.get(..c.payload.len()) == Some(&*c.payload)
    }
}
