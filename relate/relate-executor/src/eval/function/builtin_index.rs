//! The call-name index over the builtin table: a case-insensitive name to
//! its [`BuiltinRow`] in one hash probe, so resolving a call never searches
//! the table.

use super::registry::{builtins, BuiltinRow};
use crate::hash_seed::{seeded_map, SeededMap};
use relate_names::FunctionName;

/// Longest call name folded on the stack; a longer name cannot name a
/// builtin (the index build asserts every row fits).
const FOLD_BUF: usize = 64;

/// Each row's (lowercase) name to the row. The probe key is client-chosen
/// statement text, so the table is on the seeded policy (ADR-0355).
fn builtin_index() -> &'static SeededMap<&'static [u8], &'static BuiltinRow> {
    static INDEX: std::sync::OnceLock<SeededMap<&'static [u8], &'static BuiltinRow>> =
        std::sync::OnceLock::new();
    INDEX.get_or_init(|| {
        let mut map = seeded_map();
        for row in builtins() {
            assert!(
                row.name.len() <= FOLD_BUF,
                "every builtin name fits the fold buffer"
            );
            assert!(
                !row.name.bytes().any(|b| b.is_ascii_uppercase()),
                "builtin names are lowercase: the probe folds to lowercase"
            );
            map.insert(row.name.as_bytes(), row);
        }
        map
    })
}

/// Case-insensitive lookup of a builtin by call name: the name is folded
/// to lower case on the stack and probed in the index — no allocation and
/// no search of the table per call.
pub(super) fn lookup_builtin(name: &str) -> Option<&'static BuiltinRow> {
    if name.len() > FOLD_BUF {
        return None;
    }
    let mut buf = [0u8; FOLD_BUF];
    let folded = &mut buf[..name.len()];
    for (dst, src) in folded.iter_mut().zip(FunctionName::folded_bytes(name)) {
        *dst = src;
    }
    builtin_index().get(&*folded).copied()
}
