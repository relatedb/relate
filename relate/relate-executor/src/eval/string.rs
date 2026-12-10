//! String function helpers: character ranges, trim family, arg extraction,
//! normalization check, and zero-allocation ASCII case-folding comparisons.

use std::collections::HashSet;
use std::ops::Range;

use relate_core::{Error, ErrorKind, Result, Value};
use relate_ir::{BinaryOp, Expr};
use unicode_normalization::UnicodeNormalization;

use crate::overlay::ExecGraph;

pub(crate) fn string_arg(vals: &[Value], i: usize) -> Result<Option<&str>> {
    match vals.get(i) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        _ => Err(Error::ty("expected string argument")),
    }
}

/// The characters `r` of `s` (character indices, not bytes) as a slice of
/// `s`, found in one walk without copying. Both bounds clamp to the end of
/// the string, and an end before the start selects nothing.
///
/// A character index below the first non-ASCII character is its own byte
/// offset, so the walk is replaced by one word-at-a-time `is_ascii` scan of
/// the prefix (memory speed, no per-character decode): `substring(s, i, 1)`
/// over a long ASCII string reads `i` bytes in bulk instead of decoding `i`
/// characters.
pub(crate) fn char_range(s: &str, r: Range<usize>) -> &str {
    let byte = |s: &str, c: usize| match s.as_bytes().get(..c) {
        // Past the byte length, no string has `c` characters: the end.
        None => s.len(),
        Some(prefix) if prefix.is_ascii() => c,
        Some(_) => s.char_indices().nth(c).map_or(s.len(), |(b, _)| b),
    };
    let rest = &s[byte(s, r.start)..];
    &rest[..byte(rest, r.end.saturating_sub(r.start))]
}

/// The conservative byte-expansion factor for Unicode normalization
/// (`NFC`/`NFD`/`NFKC`/`NFKD`) and case mapping (`toLower`/`toUpper`):
/// compatibility decomposition and SpecialCasing can expand each input byte
/// into several output bytes (combining marks, ligature and case expansions),
/// and Unicode's data puts the worst observed expansion at about 12 output
/// bytes per input byte. Charging `len × 12` before the allocation is the
/// sound upper bound the ADR-0463 seam needs; the actual allocation is then
/// checked against the cap rather than the allocator.
pub(crate) const UNICODE_EXPANSION_BYTES_PER_INPUT_BYTE: u64 = 12;

/// Charge the conservative upper bound of a Unicode normalize/case-map
/// allocation before it is built.
pub(crate) fn charge_unicode_expansion(graph: &ExecGraph<'_>, input: &str) -> Result<()> {
    graph.charge_expression(
        (input.len() as u64).saturating_mul(UNICODE_EXPANSION_BYTES_PER_INPUT_BYTE),
    )
}

/// Case-folding transform (`toLower`/`lower` vs `toUpper`/`upper`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaseFold {
    Lower,
    Upper,
}

impl CaseFold {
    /// If `expr` is a 1-arg non-distinct `toLower`/`lower`/`toUpper`/`upper`
    /// call (consulted via the one builtin registry), return `(fold, inner_arg)`.
    pub(crate) fn unwrap_expr(expr: &Expr) -> Option<(Self, &Expr)> {
        let (name, arg) = super::unary_plain_call(expr)?;
        let fold = name.with_str(super::function::case_fold_for)?;
        Some((fold, arg))
    }

    /// Whether `b` is an ASCII byte that can never appear in the output of
    /// this case fold (uppercase ASCII for `Lower`, lowercase ASCII for `Upper`).
    #[inline]
    fn forbids_ascii_byte(self, b: u8) -> bool {
        match self {
            Self::Lower => b.is_ascii_uppercase(),
            Self::Upper => b.is_ascii_lowercase(),
        }
    }

    #[inline]
    fn fold_ascii_byte(self, b: u8) -> u8 {
        match self {
            Self::Lower => b.to_ascii_lowercase(),
            Self::Upper => b.to_ascii_uppercase(),
        }
    }

    /// Validate that `v` is a legal input to `toLower`/`toUpper` (`String` or `Null`).
    #[inline]
    pub(crate) fn validate_arg(v: &Value) -> Result<()> {
        match v {
            Value::String(_) | Value::Null => Ok(()),
            _ => Err(Error::ty("expected string")),
        }
    }

    /// Apply this case fold to `v`, reusing the `Arc<str>` without
    /// allocation when `v` is already ASCII in the target case.
    pub(crate) fn eval_value(self, graph: &ExecGraph<'_>, v: Value) -> Result<Value> {
        Self::validate_arg(&v)?;
        match v {
            Value::String(s) => {
                charge_unicode_expansion(graph, &s)?;
                if s.is_ascii() && !s.bytes().any(|b| self.forbids_ascii_byte(b)) {
                    return Ok(Value::String(s));
                }
                let out = match self {
                    Self::Lower => s.to_lowercase(),
                    Self::Upper => s.to_uppercase(),
                };
                Ok(Value::String(out.into()))
            }
            Value::Null => Ok(Value::Null),
            _ => unreachable!("validate_arg admits only String and Null"),
        }
    }
}

/// Binary operators that can evaluate ASCII case-folded string comparisons
/// without allocating a folded copy of either operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaseFoldCmpOp {
    Eq,
    Neq,
    Contains,
    StartsWith,
    EndsWith,
}

impl CaseFoldCmpOp {
    #[inline]
    pub(crate) fn from_binary(op: BinaryOp) -> Option<Self> {
        Some(match op {
            BinaryOp::Eq => Self::Eq,
            BinaryOp::Neq => Self::Neq,
            BinaryOp::Contains => Self::Contains,
            BinaryOp::StartsWith => Self::StartsWith,
            BinaryOp::EndsWith => Self::EndsWith,
            _ => return None,
        })
    }

    #[inline]
    fn into_binary(self) -> BinaryOp {
        match self {
            Self::Eq => BinaryOp::Eq,
            Self::Neq => BinaryOp::Neq,
            Self::Contains => BinaryOp::Contains,
            Self::StartsWith => BinaryOp::StartsWith,
            Self::EndsWith => BinaryOp::EndsWith,
        }
    }
}

/// Which side(s) of a binary string comparison carry a [`CaseFold`] wrapper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FoldedSides {
    Left(CaseFold),
    Right(CaseFold),
    Both(CaseFold),
}

impl FoldedSides {
    /// Construct from optional left/right case-fold wrappers; mismatched
    /// folds (`toLower` vs `toUpper`) return `None`.
    #[inline]
    pub(crate) fn from_folds(left: Option<CaseFold>, right: Option<CaseFold>) -> Option<Self> {
        match (left, right) {
            (Some(lf), Some(rf)) if lf == rf => Some(Self::Both(lf)),
            (Some(lf), None) => Some(Self::Left(lf)),
            (None, Some(rf)) => Some(Self::Right(rf)),
            _ => None,
        }
    }

    /// Recognize case-folded comparison operands from `(left, right)` expressions,
    /// returning `(sides, unfolded_left, unfolded_right)` when eligible.
    pub(crate) fn between_exprs<'e>(
        left: &'e Expr,
        right: &'e Expr,
    ) -> Option<(Self, &'e Expr, &'e Expr)> {
        let l_unwrapped = CaseFold::unwrap_expr(left);
        let r_unwrapped = CaseFold::unwrap_expr(right);
        let sides = Self::from_folds(l_unwrapped.map(|(f, _)| f), r_unwrapped.map(|(f, _)| f))?;
        let l_expr = l_unwrapped.map_or(left, |(_, inner)| inner);
        let r_expr = r_unwrapped.map_or(right, |(_, inner)| inner);
        Some((sides, l_expr, r_expr))
    }

    #[inline]
    pub(crate) fn left(self) -> Option<CaseFold> {
        match self {
            Self::Left(f) | Self::Both(f) => Some(f),
            Self::Right(_) => None,
        }
    }

    #[inline]
    pub(crate) fn right(self) -> Option<CaseFold> {
        match self {
            Self::Right(f) | Self::Both(f) => Some(f),
            Self::Left(_) => None,
        }
    }
}

/// Compare two ASCII byte slices under `op` using the caller-provided byte
/// equality predicate (`same`). Owns every length guard and slice walk once.
#[inline]
fn cmp_bytes_with(op: CaseFoldCmpOp, a: &[u8], b: &[u8], same: impl Fn(&u8, &u8) -> bool) -> bool {
    let slice_eq =
        |x: &[u8], y: &[u8]| x.len() == y.len() && x.iter().zip(y).all(|(l, r)| same(l, r));
    match op {
        CaseFoldCmpOp::Eq => slice_eq(a, b),
        CaseFoldCmpOp::Neq => !slice_eq(a, b),
        CaseFoldCmpOp::StartsWith => a.len() >= b.len() && slice_eq(&a[..b.len()], b),
        CaseFoldCmpOp::EndsWith => a.len() >= b.len() && slice_eq(&a[a.len() - b.len()..], b),
        CaseFoldCmpOp::Contains => {
            b.is_empty() || (a.len() >= b.len() && a.windows(b.len()).any(|w| slice_eq(w, b)))
        }
    }
}

/// Evaluate a binary comparison where one or both operands are logically
/// wrapped in [`CaseFold`], avoiding per-row string allocation when both
/// operands are ASCII strings.
pub(crate) fn cmp_case_folded(
    graph: &ExecGraph<'_>,
    op: CaseFoldCmpOp,
    sides: FoldedSides,
    lhs: Value,
    rhs: Value,
) -> Result<Value> {
    if sides.left().is_some() {
        CaseFold::validate_arg(&lhs)?;
    }
    if sides.right().is_some() {
        CaseFold::validate_arg(&rhs)?;
    }

    if let (Value::String(a), Value::String(b)) = (&lhs, &rhs) {
        if a.is_ascii() && b.is_ascii() {
            let ab = a.as_bytes();
            let bb = b.as_bytes();
            let matched = match sides {
                FoldedSides::Both(_) => cmp_bytes_with(op, ab, bb, u8::eq_ignore_ascii_case),
                FoldedSides::Left(fold) => {
                    if bb.iter().any(|&byte| fold.forbids_ascii_byte(byte)) {
                        matches!(op, CaseFoldCmpOp::Neq)
                    } else {
                        cmp_bytes_with(op, ab, bb, u8::eq_ignore_ascii_case)
                    }
                }
                FoldedSides::Right(fold) => {
                    cmp_bytes_with(op, ab, bb, |&x, &y| x == fold.fold_ascii_byte(y))
                }
            };
            return Ok(Value::Bool(matched));
        }
    }

    let l = match sides.left() {
        Some(fold) => fold.eval_value(graph, lhs)?,
        None => lhs,
    };
    let r = match sides.right() {
        Some(fold) => fold.eval_value(graph, rhs)?,
        None => rhs,
    };
    super::binary_pure(graph.cancel_token(), op.into_binary(), l, r)
}

#[derive(Clone, Copy)]
pub(crate) enum TrimMode {
    Both,
    Leading,
    Trailing,
}

pub(crate) fn java_whitespace(c: char) -> bool {
    match c {
        '\u{001C}'..='\u{001F}' => true,
        '\u{00A0}' | '\u{2007}' | '\u{202F}' | '\u{0085}' => false,
        _ => c.is_whitespace(),
    }
}

/// What a trim call matches: the Unicode whitespace set, or the explicit
/// characters the optional second argument names. An empty set contains no
/// character, so the empty-string trim returns its input unchanged without
/// a branch.
enum TrimChars {
    Whitespace,
    Set(HashSet<char>),
}

impl TrimChars {
    fn contains(&self, c: char) -> bool {
        match self {
            Self::Whitespace => java_whitespace(c),
            Self::Set(set) => set.contains(&c),
        }
    }
}

pub(crate) fn trim_function(vals: &[Value], mode: TrimMode, strict_single: bool) -> Result<Value> {
    let Some(input) = vals.first() else {
        return Err(Error::semantic("trim function requires an argument"));
    };
    if input.is_null() || vals.get(1).is_some_and(Value::is_null) {
        return Ok(Value::Null);
    }
    let Value::String(input) = input else {
        return Err(Error::invalid_argument_type("trim input must be a string"));
    };
    let chars = match vals.get(1) {
        None => TrimChars::Whitespace,
        Some(Value::String(chars)) => {
            if strict_single && chars.chars().count() != 1 {
                // Live Neo4j 2026.10.1: the ArgumentError class (ADR-0565).
                return Err(Error::argument_value_kind(
                    ErrorKind::InvalidArgumentValue,
                    "trim character string must contain one character",
                ));
            }
            TrimChars::Set(chars.chars().collect())
        }
        Some(_) => {
            return Err(Error::invalid_argument_type(
                "trim character string must be a string",
            ))
        }
    };
    let out = match mode {
        TrimMode::Both => input.trim_matches(|c| chars.contains(c)),
        TrimMode::Leading => input.trim_start_matches(|c| chars.contains(c)),
        TrimMode::Trailing => input.trim_end_matches(|c| chars.contains(c)),
    };
    Ok(Value::String(out.into()))
}

/// The comma spelling `trim(trimSpecification [, trimCharacterString],
/// input)` (the parser lowers it to `trim_spec`): the specification is an
/// ordinary expression, so the direction is chosen here at run time. Every
/// null argument yields null; a specification that is not the STRING
/// `'leading'`/`'trailing'`/`'both'` (case-insensitive) is a type error. The
/// trim itself reuses [`trim_function`], the direction-named entries' one
/// implementation, including their strict single-character rule.
pub(crate) fn trim_spec_function(vals: &[Value]) -> Result<Value> {
    let Some((spec, rest)) = vals.split_first() else {
        return Err(Error::semantic("trim_spec function requires arguments"));
    };
    if spec.is_null() || rest.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let Value::String(spec) = spec else {
        return Err(Error::invalid_argument_type(
            "trim specification must be a string",
        ));
    };
    let mode = match spec.to_ascii_uppercase().as_str() {
        "LEADING" => TrimMode::Leading,
        "TRAILING" => TrimMode::Trailing,
        "BOTH" => TrimMode::Both,
        _ => {
            return Err(Error::ty(format!(
                "InvalidArgumentValue: trim specification must be 'leading', 'trailing' \
                 or 'both', got '{spec}'"
            )))
        }
    };
    // The parser's 3-argument spelling is (specification, characters, input);
    // `trim_function` takes (input, characters).
    let args = match rest {
        [input] => vec![input.clone()],
        [chars, input] => vec![input.clone(), chars.clone()],
        _ => {
            return Err(Error::semantic(
                "trim_spec function requires two or three arguments",
            ))
        }
    };
    trim_function(&args, mode, true)
}

pub(crate) fn is_normalized(s: &str, form: &str) -> bool {
    let normalized: String = match form.to_ascii_uppercase().as_str() {
        "NFD" => s.nfd().collect(),
        "NFKC" => s.nfkc().collect(),
        "NFKD" => s.nfkd().collect(),
        _ => s.nfc().collect(),
    };
    normalized == s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_range_slices_by_character_and_clamps_at_the_end() {
        // Five characters of 1, 2, 4, 1 and 2 bytes.
        let s = "añ😀bç";
        assert_eq!(char_range(s, 0..5), s);
        assert_eq!(char_range(s, 1..3), "ñ😀");
        assert_eq!(char_range(s, 2..4), "😀b");
        assert_eq!(char_range(s, 4..5), "ç");
        assert_eq!(char_range(s, 3..usize::MAX), "bç");
        assert_eq!(char_range(s, 0..99), s);
        // Empty: zero width, start at or past the end, or end before start.
        assert_eq!(char_range(s, 0..0), "");
        assert_eq!(char_range(s, 5..9), "");
        assert_eq!(char_range(s, usize::MAX..usize::MAX), "");
        assert_eq!(char_range(s, Range { start: 3, end: 1 }), "");
        assert_eq!(char_range("", 0..1), "");
    }

    #[test]
    fn char_range_ascii_prefix_fast_path_agrees_with_the_character_walk() {
        // Mixed strings put the first non-ASCII character at every offset, so
        // the prefix check flips from the fast path to the walk mid-range.
        // One overshoot bound (`0..=n + 2`) serves start and end: it covers
        // each bound at, one past and two past the character count (clamp).
        for s in [
            "",
            "abcdef",
            "añcdef",
            "abñdef",
            "abcdeñ",
            "😀bcdef",
            "abcd😀f",
        ] {
            let n = s.chars().count();
            for start in 0..=n + 2 {
                for end in 0..=n + 2 {
                    let walked: String = s
                        .chars()
                        .skip(start)
                        .take(end.saturating_sub(start))
                        .collect();
                    assert_eq!(char_range(s, start..end), walked, "{s:?} {start}..{end}");
                }
            }
        }
    }

    #[test]
    fn trim_spec_selects_the_direction_and_propagates_null() {
        let s = |v: &str| Value::String(v.into());
        let trim = |vals: Vec<Value>| trim_spec_function(&vals).unwrap();

        assert_eq!(
            trim(vec![s("LEADING"), s("x"), s("xxxhelloxxx")]),
            s("helloxxx")
        );
        assert_eq!(
            trim(vec![s("trailing"), s("x"), s("xxxhelloxxx")]),
            s("xxxhello")
        );
        assert_eq!(trim(vec![s("Both"), s("x"), s("xxxhelloxxx")]), s("hello"));
        // No trim character string: the whitespace default applies.
        assert_eq!(trim(vec![s("leading"), s("  hi  ")]), s("hi  "));
        // Null anywhere is null.
        assert_eq!(trim(vec![Value::Null, s("x"), s("hello")]), Value::Null);
        assert_eq!(
            trim(vec![s("leading"), Value::Null, s("hello")]),
            Value::Null
        );
        // An unknown specification is a type error, not a default.
        assert!(trim_spec_function(&[s("middle"), s("hello")]).is_err());
    }

    #[test]
    fn case_fold_eval_reuses_arc_when_already_ascii_in_target_case() {
        let g = crate::graph::Graph::default();
        let eg = ExecGraph::read(&g);

        let lower_arc: std::sync::Arc<str> = std::sync::Arc::from("berlin-123");
        let out = CaseFold::Lower
            .eval_value(&eg, Value::String(std::sync::Arc::clone(&lower_arc)))
            .unwrap();
        let Value::String(out_arc) = out else {
            panic!("expected string");
        };
        assert!(
            std::sync::Arc::ptr_eq(&lower_arc, &out_arc),
            "already-lowercase ASCII must reuse Arc without allocating"
        );

        let upper_arc: std::sync::Arc<str> = std::sync::Arc::from("BERLIN-123");
        let out = CaseFold::Upper
            .eval_value(&eg, Value::String(std::sync::Arc::clone(&upper_arc)))
            .unwrap();
        let Value::String(out_arc) = out else {
            panic!("expected string");
        };
        assert!(
            std::sync::Arc::ptr_eq(&upper_arc, &out_arc),
            "already-uppercase ASCII must reuse Arc without allocating"
        );
    }

    #[test]
    fn cmp_case_folded_matches_materialized_binary_pure_across_ascii_unicode_and_errors() {
        let g = crate::graph::Graph::default();
        let eg = ExecGraph::read(&g);
        let ops = [
            CaseFoldCmpOp::Eq,
            CaseFoldCmpOp::Neq,
            CaseFoldCmpOp::Contains,
            CaseFoldCmpOp::StartsWith,
            CaseFoldCmpOp::EndsWith,
        ];
        let samples: Vec<Value> = vec![
            Value::Null,
            Value::Int(42),
            Value::String("".into()),
            Value::String("berlin".into()),
            Value::String("Berlin".into()),
            Value::String("BERLIN".into()),
            Value::String("ber".into()),
            Value::String("BER".into()),
            Value::String("lin".into()),
            Value::String("LIN".into()),
            Value::String("erL".into()),
            Value::String("straße".into()),
            Value::String("STRASSE".into()),
            Value::String("München".into()),
            Value::String("münchen".into()),
            Value::String("İstanbul".into()),
        ];

        for fold in [CaseFold::Lower, CaseFold::Upper] {
            for sides in [
                FoldedSides::Left(fold),
                FoldedSides::Right(fold),
                FoldedSides::Both(fold),
            ] {
                for op in ops {
                    for lhs in &samples {
                        for rhs in &samples {
                            let expected = (|| -> Result<Value> {
                                let l = match sides {
                                    FoldedSides::Left(f) | FoldedSides::Both(f) => {
                                        f.eval_value(&eg, lhs.clone())?
                                    }
                                    FoldedSides::Right(_) => lhs.clone(),
                                };
                                let r = match sides {
                                    FoldedSides::Right(f) | FoldedSides::Both(f) => {
                                        f.eval_value(&eg, rhs.clone())?
                                    }
                                    FoldedSides::Left(_) => rhs.clone(),
                                };
                                super::super::binary_pure(None, op.into_binary(), l, r)
                            })();
                            let actual = cmp_case_folded(&eg, op, sides, lhs.clone(), rhs.clone());
                            assert_eq!(
                                actual.is_ok(),
                                expected.is_ok(),
                                "ok/err mismatch for {op:?} {sides:?} ({lhs:?}, {rhs:?}): actual={actual:?} expected={expected:?}"
                            );
                            if let (Ok(a), Ok(e)) = (actual, expected) {
                                assert_eq!(
                                    a, e,
                                    "value mismatch for {op:?} {sides:?} ({lhs:?}, {rhs:?})"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
