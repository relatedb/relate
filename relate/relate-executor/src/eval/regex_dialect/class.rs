//! Java's character-class state machine and ASCII case folding: nesting
//! depth, in-class `\Q…\E` quoting, range-operator and leading-caret
//! tracking, and under `(?i)` without `(?u)` spelling folded member
//! letters and ranges (`[a-c]` is `[a-cA-C]`) while skipping `(?x)`
//! free-spacing trivia and `\Q…\E` delimiters around `-`.

use super::flags::Flags;
use super::literal::{ascii_other_case, escaped_char, fold_spelling, push_hex, SpanContext};
use super::sets::{free_spacing_prefix, RANGE_SLOT_VT};
use super::JavaRefusal;

/// Byte length (`Some(2)`) when `rest` starts with one of the two
/// doubled character-class set operators (`&&` intersection, `~~`
/// symmetric difference).
pub(super) fn doubled_operator(rest: &str) -> Option<usize> {
    (rest.starts_with("&&") || rest.starts_with("~~")).then_some(2)
}

/// How an escape or folded class element inside a character class
/// affects range tracking.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClassAtom {
    /// One character that can start or end a class range.
    Member,
    /// A character set (`\w`, `\d`, `\s`, `\h`, `\v`, `\p{…}`) or
    /// completed range that cannot start a range.
    Set,
}

/// Range-operator and leading-caret state inside one character-class
/// nesting level.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClassState {
    /// Immediately after an un-negated `[` with no class element or
    /// `(?x)` trivia emitted yet. An empty `\Q\E` leaves this state
    /// intact so `[\Q\E^a]` negates the class, matching Java's
    /// pre-parse `\Q\E` removal.
    AfterOpen,
    /// Immediately after an un-negated `[` followed only by skipped
    /// `(?x)` whitespace/comments: a subsequent `^` is a literal
    /// member in Java, not class negation, so it must be escaped as
    /// `\^`.
    AfterOpenTrivia,
    /// No preceding member that can start a range (immediately after `[^`,
    /// just finished a range, after `&&`/`~~`, or after a set escape).
    Start,
    /// Just parsed a single member that can start a range if followed
    /// by an unescaped `-`.
    AfterMember,
    /// Saw an unescaped `-` right after a member: the next member ends
    /// that range.
    PendingRange,
}

impl ClassState {
    fn after_member(self) -> Self {
        match self {
            ClassState::PendingRange => ClassState::Start,
            ClassState::AfterOpen
            | ClassState::AfterOpenTrivia
            | ClassState::Start
            | ClassState::AfterMember => ClassState::AfterMember,
        }
    }

    fn after_dash(self) -> Self {
        match self {
            // `-` right after a member opens a range.
            ClassState::AfterMember => ClassState::PendingRange,
            // `-` at the start of a class (`[-a]`, `[^-a]`) or right
            // after a completed range (`[a-z-0]`) is a literal member.
            ClassState::AfterOpen | ClassState::AfterOpenTrivia | ClassState::Start => {
                ClassState::AfterMember
            }
            // A second `-` after a range operator (`[a--b]`) ends the range.
            ClassState::PendingRange => ClassState::Start,
        }
    }

    fn at_start(self) -> bool {
        matches!(
            self,
            ClassState::AfterOpen | ClassState::AfterOpenTrivia | ClassState::Start
        )
    }
}

/// Character-class nesting stack: Java classes nest (`[a[b-c]]`), and
/// each nesting level tracks its own range and leading-caret state. An
/// unbalanced bracket is left to the engines' own rejection.
#[derive(Default)]
pub(super) struct ClassStack {
    levels: Vec<ClassState>,
    /// Whether the walk is currently inside a `\Q…\E` quoted span
    /// within a character class. Invariant: `in_quote` is only ever
    /// `true` while `levels` is non-empty (inside a class, `[` and `]`
    /// are quoted and cannot open or close a class).
    in_quote: bool,
}

impl ClassStack {
    /// Whether the walk is currently inside a character class.
    pub(super) fn context(&self) -> SpanContext {
        SpanContext::at(self.levels.len())
    }

    /// Whether the walk is currently inside a `\Q…\E` span within a
    /// character class.
    pub(super) fn in_quote(&self) -> bool {
        self.in_quote
    }

    /// Enters a `\Q…\E` quoted span inside the current character class.
    pub(super) fn enter_quote(&mut self) {
        self.in_quote = true;
    }

    /// Leaves the active `\Q…\E` quoted span inside the current character
    /// class.
    pub(super) fn leave_quote(&mut self) {
        self.in_quote = false;
    }

    /// Enters a new character class (`negated` when `[^` was consumed).
    pub(super) fn open(&mut self, negated: bool) {
        self.levels.push(if negated {
            ClassState::Start
        } else {
            ClassState::AfterOpen
        });
    }

    /// Leaves the innermost character class (a nested class counts as a
    /// set atom in its enclosing class).
    pub(super) fn close(&mut self) {
        self.levels.pop();
        self.apply_atom(ClassAtom::Set);
    }

    /// Whether the next member closes a pending `-` range.
    pub(super) fn ends_range(&self) -> bool {
        self.levels.last() == Some(&ClassState::PendingRange)
    }

    /// Whether no preceding member can start a range at the current
    /// position (so a bare `-` is a literal member, not a range operator).
    fn at_start(&self) -> bool {
        self.levels.last().is_some_and(|s| s.at_start())
    }

    /// Whether a `^` at the current position was preceded by skipped
    /// `(?x)` trivia right after `[` and must be escaped as `\^` to stay
    /// a literal member.
    pub(super) fn escapes_leading_caret(&self) -> bool {
        self.levels.last() == Some(&ClassState::AfterOpenTrivia)
    }

    /// Whether an unquoted `^` at the current position acts as class
    /// negation right after `[` (including after an empty `\Q\E`).
    pub(super) fn is_leading_negation(&self) -> bool {
        self.levels.last() == Some(&ClassState::AfterOpen)
    }

    fn transition(&mut self, next: impl FnOnce(ClassState) -> ClassState) {
        if let Some(state) = self.levels.last_mut() {
            *state = next(*state);
        }
    }

    /// Records skipped `(?x)` trivia inside the current class.
    pub(super) fn note_trivia(&mut self) {
        self.transition(|state| match state {
            ClassState::AfterOpen => ClassState::AfterOpenTrivia,
            other => other,
        });
    }

    pub(super) fn reset(&mut self) {
        self.transition(|_| ClassState::Start);
    }

    pub(super) fn note_member(&mut self) {
        self.transition(ClassState::after_member);
    }

    pub(super) fn note_dash(&mut self) {
        self.transition(ClassState::after_dash);
    }

    pub(super) fn apply_atom(&mut self, atom: ClassAtom) {
        match atom {
            ClassAtom::Member => self.note_member(),
            ClassAtom::Set => self.reset(),
        }
    }

    /// The folded spelling of the member, or range, at the start of
    /// `rest`, with the bytes it covers — `None` when nothing there needs
    /// folding (a member that is no ASCII letter, a range covering none),
    /// so the walk reads the text on. Reads and updates this stack's
    /// range and quote state internally: when a `-` range is pending, the
    /// member ends it and cannot start a new one. When `flags.comments`
    /// (`(?x)`) is set, whitespace and `#` comments around `-` are
    /// skipped and consumed as part of the folded range; `\Q…\E` quote
    /// boundaries abutting `-` are crossed cleanly so `[\Qb\E-c]`,
    /// `[a-\Qb\E]`, `[\Qab\E-z]`, and `[a-\Qcd\E]` fold as true ranges.
    pub(super) fn fold_member(
        &mut self,
        rest: &str,
        flags: Flags,
    ) -> Result<Option<(String, usize)>, JavaRefusal> {
        let Some((low, low_len, range_only)) = self.leading_member(rest)? else {
            return Ok(None);
        };
        if !self.ends_range() {
            if let Some((high, tail_len, end_in_quote)) =
                range_tail(&rest[low_len..], self.in_quote, flags)?
            {
                let Some(spelling) = fold_range(low, high) else {
                    return Ok(None);
                };
                self.in_quote = end_in_quote;
                self.apply_atom(ClassAtom::Set);
                return Ok(Some((spelling, low_len + tail_len)));
            }
        }
        if range_only {
            return Ok(None);
        }
        if let Some(spelling) = fold_spelling(low, SpanContext::InClass) {
            self.apply_atom(ClassAtom::Member);
            return Ok(Some((spelling, low_len)));
        }
        Ok(None)
    }

    /// Reads the member at the start of `rest` for [`fold_member`],
    /// returning `(char, byte_len, range_only)`. `range_only` is `true`
    /// for a leading literal `-` (`[--B]`) or a `\v` range start
    /// (`[\v-C]`), which participate in range folding only when a range
    /// tail actually follows.
    fn leading_member(&self, rest: &str) -> Result<Option<(char, usize, bool)>, JavaRefusal> {
        if !self.in_quote && self.is_leading_negation() && rest.starts_with('^') {
            return Ok(None);
        }
        if let Some((c, len)) = read_member(rest, self.in_quote)? {
            return Ok(Some((c, len, false)));
        }
        if !self.in_quote && !self.ends_range() {
            if self.at_start() && rest.starts_with('-') {
                return Ok(Some(('-', 1, true)));
            }
            if rest.starts_with(r"\v") {
                return Ok(Some((RANGE_SLOT_VT, r"\v".len(), true)));
            }
        }
        Ok(None)
    }
}

/// One class member as the character it names, with its byte length:
/// inside a `\Q…\E` span, every character until `\E` is a literal
/// member; outside, a literal that is not class syntax or an escape
/// naming one character. `None` for anything else — class syntax, a set
/// escape, or `\E` closing a quote — which the walk reads on its own.
fn read_member(rest: &str, in_quote: bool) -> Result<Option<(char, usize)>, JavaRefusal> {
    if in_quote {
        if rest.is_empty() || rest.starts_with(r"\E") {
            return Ok(None);
        }
        let c = rest
            .chars()
            .next()
            .expect("non-empty slice has a leading char");
        return Ok(Some((c, c.len_utf8())));
    }
    let Some(c) = rest.chars().next() else {
        return Ok(None);
    };
    if doubled_operator(rest).is_some() {
        return Ok(None);
    }
    match c {
        '[' | ']' | '-' => Ok(None),
        '\\' => Ok(escaped_char(&rest[1..])?.map(|decoded| (decoded.c, 1 + decoded.used))),
        c => Ok(Some((c, c.len_utf8()))),
    }
}

/// Byte length of leading `(?x)` free-spacing trivia when `flags.comments` is active.
pub(super) fn skip_trivia(rest: &str, flags: Flags) -> usize {
    if flags.comments {
        free_spacing_prefix(rest)
    } else {
        0
    }
}

/// Advances from a range's start member to an unquoted `-`: if inside
/// `\Q…\E`, requires an immediate `\E` to exit the quote (a `-` still
/// inside `\Q…\E` is a literal member, never a range operator); then
/// skips any `(?x)` trivia and empty `\Q\E` spans.
fn skip_to_dash(rest: &str, in_quote: bool, flags: Flags) -> Option<usize> {
    let mut pos = 0;
    if in_quote {
        if !rest.starts_with(r"\E") {
            return None;
        }
        pos += r"\E".len();
    }
    loop {
        let trivia = skip_trivia(&rest[pos..], flags);
        if trivia > 0 {
            pos += trivia;
            continue;
        }
        if rest[pos..].starts_with(r"\Q\E") {
            pos += r"\Q\E".len();
            continue;
        }
        return Some(pos);
    }
}

/// Advances from right after `-` to the range's end member, skipping
/// `(?x)` trivia and empty `\Q\E` spans and entering a non-empty `\Q`
/// if one starts the end member. Returns `(bytes_skipped, end_in_quote)`.
fn skip_to_range_end(rest: &str, flags: Flags) -> (usize, bool) {
    let mut pos = 0;
    loop {
        let trivia = skip_trivia(&rest[pos..], flags);
        if trivia > 0 {
            pos += trivia;
            continue;
        }
        if rest[pos..].starts_with(r"\Q\E") {
            pos += r"\Q\E".len();
            continue;
        }
        if rest[pos..].starts_with(r"\Q") {
            pos += r"\Q".len();
            return (pos, true);
        }
        return (pos, false);
    }
}

/// If `rest` continues a character-class range (`- <member>`, crossing
/// `(?x)` free-spacing trivia and `\Q…\E` quote delimiters around `-`),
/// returns `(end_char, total_bytes_consumed, end_in_quote)`. In a
/// range-end position outside a quote Java reads `\v` as the single
/// character VT (`\x0B`).
fn range_tail(
    rest: &str,
    in_quote: bool,
    flags: Flags,
) -> Result<Option<(char, usize, bool)>, JavaRefusal> {
    let Some(gap1) = skip_to_dash(rest, in_quote, flags) else {
        return Ok(None);
    };
    let Some(after_dash) = rest[gap1..].strip_prefix('-') else {
        return Ok(None);
    };
    let (gap2, end_in_quote) = skip_to_range_end(after_dash, flags);
    let tail = &after_dash[gap2..];
    let (high, high_len) = match read_member(tail, end_in_quote)? {
        Some(end) => end,
        None if !end_in_quote && tail.starts_with(r"\v") => (RANGE_SLOT_VT, r"\v".len()),
        None => return Ok(None),
    };
    Ok(Some((high, gap1 + 1 + gap2 + high_len, end_in_quote)))
}

/// Whether the text after a class member makes it a range's start
/// (`- <member>`, crossing `(?x)` free-spacing trivia and `\Q…\E`
/// delimiters).
pub(super) fn starts_range(rest: &str, flags: Flags) -> Result<bool, JavaRefusal> {
    Ok(range_tail(rest, false, flags)?.is_some())
}

/// A range's members with their ASCII folds, `None` for a range that
/// covers no ASCII letter. A reversed range keeps its order so the
/// engine rejects it, as Java does.
fn fold_range(low: char, high: char) -> Option<String> {
    let mut folded = Vec::new();
    for (first, last) in [('a', 'z'), ('A', 'Z')] {
        let from = low.max(first);
        let to = high.min(last);
        if from <= to {
            let other_from = ascii_other_case(from).expect("clamped within an ASCII letter range");
            let other_to = ascii_other_case(to).expect("clamped within an ASCII letter range");
            folded.push((other_from, other_to));
        }
    }
    if folded.is_empty() && low <= high {
        return None;
    }
    let mut spelled = String::new();
    push_hex(&mut spelled, low);
    spelled.push('-');
    push_hex(&mut spelled, high);
    for (from, to) in folded {
        push_hex(&mut spelled, from);
        spelled.push('-');
        push_hex(&mut spelled, to);
    }
    Some(spelled)
}
