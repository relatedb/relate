//! The Java-dialect rewrite behind `=~` and `string.regexReplace`.
//!
//! The Cypher manual documents `=~` as the Java regular-expression
//! dialect, and the reference engine compiles each pattern with
//! `java.util.regex.Pattern.compile` and no flags. Where the engines
//! below differ from Java's reading, this module is the one place that
//! reconciles them — the cache beside it owns admission, recency and
//! the program budget, never the dialect.
//!
//! One walk reads a pattern twice over (ADR-0763): it rewrites the
//! constructs the engines below lack — `\R` becomes Java's own
//! linebreak alternation, a bare `.` excludes Java's line terminators,
//! a `\Q…\E` span becomes escaped literals,
//! both spelled so an inline `(?x)` cannot strip them and an inline
//! `(?i)` still reaches the span's letters — and, in the same pass, it
//! classifies the constructs no automata engine can compile:
//! lookaround and backreferences, which route the pattern to the
//! bounded backtracking engine. The escapes Java refuses inside a
//! character class (`\R`, a digit backreference, `\k`) are a typed
//! rejection, so no engine accepts a spelling Java refuses.

use std::borrow::Cow;
use std::fmt;

/// Java's ASCII spelling of each class escape, the one table the
/// rewrite below consults. With no flags Java's `\w` is
/// `[a-zA-Z_0-9]` and its `\s` is `[ \t\n\x0B\f\r]` — ASCII, where the
/// engines' are Unicode. Each set is spelled as a character class so
/// it reads the same inside a class as outside one, and the space is
/// spelled `\x20` so the set keeps its meaning under an inline `(?x)`,
/// which strips literal whitespace.
///
/// `\b` is absent on purpose: Java's word boundary is Unicode-aware
/// even with the ASCII class escapes, which is what the engines below
/// already do — rewriting it would introduce a divergence, not remove
/// one.
const ASCII_CLASSES: [(char, &str); 6] = [
    ('w', "[0-9A-Za-z_]"),
    ('W', "[^0-9A-Za-z_]"),
    ('d', "[0-9]"),
    ('D', "[^0-9]"),
    ('s', r"[\x20\t\n\x0B\f\r]"),
    ('S', r"[^\x20\t\n\x0B\f\r]"),
];

/// Java's `\R`: any Unicode linebreak, the `\r\n` pair one arm before
/// the singles so preference order consumes the pair whole — Java's
/// own spelling of the construct, which is why `\R\R` still matches
/// `"\r\n"` (the first `\R` takes just the `\r`, the second the `\n`).
const LINEBREAK: &str = r"(?:\r\n|[\n\x0B\f\r\x{85}\x{2028}\x{2029}])";

/// Java's `.` outside dot-all mode: any character but its line
/// terminators — `\n`, `\r`, NEL and the two Unicode separators —
/// where the engines' bare dot excludes only `\n`.
const JAVA_DOT: &str = r"[^\n\r\x{85}\x{2028}\x{2029}]";

/// The punctuation that is syntax inside a character class, so a
/// quoted span sitting in one is escaped as exactly these members: the
/// backslash and the class's own brackets, the negation and range
/// operators, the three set operators (`&&` intersection, `--`
/// difference, `~~` symmetric difference), and the `(?x)` comment
/// marker. Every other punctuation character is a plain member there
/// unescaped — and the escaped spelling of some of them (`\<`, `\>`)
/// is not accepted inside a class at all, which is why the set is
/// narrower than the top-level one.
const CLASS_MEMBER_ESCAPES: [char; 8] = ['\\', ']', '[', '^', '-', '&', '~', '#'];

/// Where a quoted span sits, deciding the escaping policy of its
/// characters: every ASCII punctuation character is escaped at the top
/// of a pattern, only the class-syntax set inside a character class.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SpanContext {
    /// Outside any character class.
    TopLevel,
    /// Inside a character class.
    InClass,
}

impl SpanContext {
    /// The context one character of the pattern sits in, taken from
    /// the walk's class-nesting depth.
    fn at(class_depth: usize) -> SpanContext {
        if class_depth == 0 {
            SpanContext::TopLevel
        } else {
            SpanContext::InClass
        }
    }

    /// Whether `c`, a character of a quoted span, needs its backslash
    /// escape in this context: every ASCII punctuation character at
    /// the top of a pattern, only the class-syntax set inside a
    /// character class.
    fn escapes(self, c: char) -> bool {
        match self {
            SpanContext::TopLevel => c.is_ascii_punctuation(),
            SpanContext::InClass => CLASS_MEMBER_ESCAPES.contains(&c),
        }
    }
}

/// A spelling the Java dialect itself refuses (ADR-0763): the three
/// escapes that are legal at the top of a pattern but not inside a
/// character class, where the reference engine reports
/// "Illegal/unsupported escape sequence". All three map to the one
/// invalid-regex error at the cache's seam; the variants exist so the
/// rejection is testable per rule, and each renders its own reason for
/// the replace path's message.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ClassEscape {
    /// `\R` inside a character class.
    Linebreak,
    /// `\1`..=`\9` inside a character class.
    Backref,
    /// `\k` inside a character class.
    NamedBackref,
}

impl fmt::Display for ClassEscape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            ClassEscape::Linebreak => r"\R inside a character class",
            ClassEscape::Backref => "a digit backreference inside a character class",
            ClassEscape::NamedBackref => r"\k inside a character class",
        };
        f.write_str(reason)
    }
}

/// Which engine a pattern compiles on (ADR-0763).
#[derive(Debug)]
pub(super) enum Engine {
    /// The `regex` crate's automata: linear-time, the engine every
    /// pattern without lookaround or a backreference keeps — the same
    /// programs, and the same answers, as before the second engine
    /// existed.
    Automata,
    /// The bounded backtracking engine: the same dialect, the
    /// constructs the automata cannot express, and a backtracking
    /// budget whose refusal is a typed error.
    Backtrack,
}

/// A pattern's Java-dialect reading (ADR-0763): the rewritten source
/// both engines compile, and the engine its constructs need — one
/// walk's two findings, taken together because they are one reading of
/// one text.
#[derive(Debug)]
pub(super) struct Dialect<'a> {
    /// The rewritten source: each class escape in Java's ASCII
    /// spelling, `[:` escaped, `\R` and `\Q…\E` translated, a bare
    /// `.` outside dot-all as [`JAVA_DOT`].
    pub(super) source: Cow<'a, str>,
    /// The engine the pattern's constructs need.
    pub(super) engine: Engine,
}

/// The ASCII set `\<escaped>` stands for in Java, or `None` when the escape
/// is not one of the class escapes and passes through untouched.
fn ascii_class(escaped: char) -> Option<&'static str> {
    ASCII_CLASSES
        .iter()
        .find(|(spelling, _)| *spelling == escaped)
        .map(|(_, set)| *set)
}

/// A pattern rewritten so the engines read Java's dialect, and routed
/// to the engine its constructs need — or the typed rejection for a
/// spelling Java refuses.
///
/// The rewrites, all local to the walk:
///
/// * each class escape becomes the ASCII set Java gives it, taken from
///   [`ASCII_CLASSES`];
/// * the `:` of a `[:` pair is escaped, because Java has no POSIX
///   bracket classes — it reads `[[:alpha:]]` as a nested set of the
///   characters `:alph`, so `'A' =~ '[[:alpha:]]'` is false. Escaping
///   the colon stops the engines reading a POSIX class and leaves
///   exactly that set;
/// * `\R` outside a character class becomes [`LINEBREAK`];
/// * a `.` outside a character class, where the inline `s` flag is
///   off, becomes [`JAVA_DOT`] — the flag tracked through `(?s)`,
///   `(?-s)` and the scoped `(?s:…)` / `(?-s:…)`, each group restoring
///   the enclosing state at its `)`;
/// * a `\Q` starts literal quoting up to the closing `\E` or the end
///   of the pattern (Java quotes an unterminated `\Q` to the end; a
///   nested `\Q` is span text, not a second opening), the span
///   re-emitted by [`quote_span`].
///
/// The classification rides the same walk, so the pattern is lexed
/// once: outside classes and quotes, a lookaround group (`(?=`,
/// `(?!`, `(?<=`, `(?<!)`) or a backreference (`\1`.., `\k`) routes to
/// [`Engine::Backtrack`]. Everything else is copied verbatim —
/// negated classes, `\p{…}`, non-ASCII literals, inline flags, named
/// groups — and stays on [`Engine::Automata`].
pub(super) fn java_defaults(pattern: &str) -> Result<Dialect<'_>, ClassEscape> {
    // Allocated only once a rewrite is due: the overwhelmingly common
    // pattern carries none of the constructs and is borrowed through.
    let mut rewritten = String::new();
    // Whether any arm fired — an arm whose replacement is the empty
    // string (`\Q\E`) rewrote too, so the string's emptiness is not
    // the signal on its own.
    let mut rewrote = false;
    // How much of `pattern` has been flushed into the rewrite.
    let mut copied = 0;
    // Character-class nesting depth: Java classes nest (`[a[b-c]]`),
    // and the class-sensitive escapes below read it. An unbalanced
    // bracket is left to the engines' own rejection, as today.
    let mut class_depth: usize = 0;
    // The engine the walk's classification settles on — sticky, one
    // such construct routes the whole pattern.
    let mut engine = Engine::Automata;
    // Whether the inline `s` flag is on where the walk stands, and the
    // state each open group's `)` restores.
    let mut dot_all = DotAllScope::default();
    let mut cursor = pattern.char_indices().peekable();
    while let Some((at, c)) = cursor.next() {
        // The context this character sits in, derived once per
        // character: the class-sensitive arms below read it instead of
        // re-testing the raw depth.
        let context = SpanContext::at(class_depth);
        // An arm's replacement is what its trigger became, covering
        // `at` through whatever that arm consumed from the cursor — no
        // arm re-emits a character it did not consume. Every position
        // that triggers no rewrite yields `None` and leaves through
        // the one `else`; the classification arms yield `None` too,
        // reading the text without rewriting it.
        let replacement: Option<Cow<'static, str>> = match c {
            // An escape is two characters, consumed together: in `\\w`
            // the `\\` is an escaped backslash and the `w` an ordinary
            // literal.
            '\\' => match cursor.next() {
                // A quote: the span up to the closing `\E` (or the
                // pattern's end) becomes escaped literals, inside a
                // class as members. At the top of a pattern, a span
                // whose first character is a digit takes a
                // non-capturing group: a bare leading digit would merge
                // with a preceding backreference (`(a)\1\Q1x\E` would
                // read as the two-digit `\11`), and the wrapper breaks
                // the merge without changing the span's literal
                // meaning. Inside a class a digit is an ordinary member
                // and needs nothing.
                Some((_, 'Q')) => {
                    let span = quote_span(&mut cursor, context);
                    let merges_with_a_backreference = context == SpanContext::TopLevel
                        && span.starts_with(|c: char| c.is_ascii_digit());
                    Some(Cow::Owned(if merges_with_a_backreference {
                        format!("(?:{span})")
                    } else {
                        span
                    }))
                }
                // Java's linebreak is an atom outside classes and an
                // illegal escape inside one.
                Some((_, 'R')) if context == SpanContext::TopLevel => {
                    Some(Cow::Borrowed(LINEBREAK))
                }
                Some((_, 'R')) => return Err(ClassEscape::Linebreak),
                // A digit backreference or a `\k` is an atom outside
                // classes — left verbatim, routing the pattern to the
                // backtracking engine — and an illegal escape inside
                // one.
                Some((_, escaped @ ('1'..='9' | 'k'))) => {
                    if context == SpanContext::InClass {
                        return Err(match escaped {
                            'k' => ClassEscape::NamedBackref,
                            _ => ClassEscape::Backref,
                        });
                    }
                    engine = Engine::Backtrack;
                    None
                }
                Some((_, escaped)) => ascii_class(escaped).map(Cow::Borrowed),
                // A trailing lone backslash is left to the compile,
                // which rejects it as before.
                None => None,
            },
            // The colon of a `[:` pair, read from the rewritten text
            // rather than by consuming the `[`, so the bracket stays
            // part of the verbatim copy — and decided in the output,
            // where an empty `\Q\E` between two brackets leaves the
            // pair intact instead of manufacturing a POSIX class. Both
            // ends are read backwards (`next_back`, O(1) each), never
            // by scanning the pending text — a colon-heavy pattern
            // must not pay a quadratic walk.
            ':' if pattern[copied..at]
                .chars()
                .next_back()
                .or_else(|| rewritten.chars().next_back())
                .is_some_and(|previous| previous == '[') =>
            {
                Some(Cow::Borrowed(r"\:"))
            }
            // A group open outside classes: a lookaround routes to the
            // backtracking engine, and the dot-all scope takes the
            // group. A bare flag setting opens no group, so it is read
            // through its own `)`.
            '(' if context == SpanContext::TopLevel => {
                let open = group_open(cursor.clone());
                if matches!(open, GroupOpen::Lookaround) {
                    engine = Engine::Backtrack;
                }
                if matches!(open, GroupOpen::SetFlags { .. }) {
                    cursor.by_ref().find(|&(_, c)| c == ')');
                }
                dot_all.enter(open);
                None
            }
            ')' if context == SpanContext::TopLevel => {
                dot_all.leave();
                None
            }
            '.' if context == SpanContext::TopLevel && !dot_all.on() => {
                Some(Cow::Borrowed(JAVA_DOT))
            }
            // Class brackets nest in Java; the depth decides the
            // class-sensitive escapes above.
            '[' => {
                class_depth += 1;
                None
            }
            ']' => {
                class_depth = class_depth.saturating_sub(1);
                None
            }
            _ => None,
        };
        let Some(replacement) = replacement else {
            continue;
        };
        rewritten.push_str(&pattern[copied..at]);
        rewritten.push_str(&replacement);
        rewrote = true;
        // The cursor already stands past everything this arm consumed,
        // so the resume position is read from it rather than recomputed
        // per arm — the one place the two agree by construction.
        copied = cursor.peek().map_or(pattern.len(), |(next, _)| *next);
    }
    let source = if rewrote {
        rewritten.push_str(&pattern[copied..]);
        Cow::Owned(rewritten)
    } else {
        Cow::Borrowed(pattern)
    };
    Ok(Dialect { source, engine })
}

/// What a `(` outside a character class opens.
enum GroupOpen {
    /// `(?=`, `(?!`, `(?<=` or `(?<!`.
    Lookaround,
    /// `(?flags)`: sets the flags for the rest of the enclosing group.
    /// `dot_all` is the `s` flag's new value, `None` when it is left
    /// alone.
    SetFlags { dot_all: Option<bool> },
    /// `(?flags:…)`, the flagless `(?:…)` included: sets the flags for
    /// its own body only.
    ScopedFlags { dot_all: Option<bool> },
    /// A capturing or named group.
    Plain,
}

/// The inline `s` flag where the walk stands, and the state each open
/// group's `)` restores: every group but a bare flag setting opens a
/// scope, so flags set in its body end with it, as in Java.
#[derive(Default)]
struct DotAllScope {
    current: bool,
    open: Vec<bool>,
}

impl DotAllScope {
    fn on(&self) -> bool {
        self.current
    }

    fn enter(&mut self, group: GroupOpen) {
        let set = match group {
            GroupOpen::SetFlags { dot_all } => dot_all,
            GroupOpen::ScopedFlags { dot_all } => {
                self.open.push(self.current);
                dot_all
            }
            GroupOpen::Lookaround | GroupOpen::Plain => {
                self.open.push(self.current);
                None
            }
        };
        self.current = set.unwrap_or(self.current);
    }

    /// An unbalanced `)` is left to the engines' own rejection.
    fn leave(&mut self) {
        if let Some(restored) = self.open.pop() {
            self.current = restored;
        }
    }
}

/// Reads the group a `(` opens from a copy of the cursor standing just
/// past it, without consuming anything: the walk still copies the
/// group's text verbatim.
fn group_open(mut ahead: std::iter::Peekable<std::str::CharIndices<'_>>) -> GroupOpen {
    if !matches!(ahead.next(), Some((_, '?'))) {
        return GroupOpen::Plain;
    }
    match ahead.peek() {
        Some((_, '=' | '!')) => return GroupOpen::Lookaround,
        Some((_, '<')) => {
            ahead.next();
            return match ahead.next() {
                Some((_, '=' | '!')) => GroupOpen::Lookaround,
                _ => GroupOpen::Plain,
            };
        }
        _ => {}
    }
    let mut dot_all = None;
    let mut negated = false;
    for (_, c) in ahead {
        match c {
            '-' => negated = true,
            's' => dot_all = Some(!negated),
            ')' => return GroupOpen::SetFlags { dot_all },
            ':' => return GroupOpen::ScopedFlags { dot_all },
            c if c.is_ascii_alphabetic() => {}
            _ => return GroupOpen::Plain,
        }
    }
    GroupOpen::Plain
}

/// The literal spelling of one `\Q…\E` span, taken from the cursor
/// (which stands just past the `Q`) and leaving it just past the
/// closing `\E`, or at the end of an unterminated quote — Java quotes
/// to the end. Every character of the span is re-emitted by
/// [`push_literal`] so no engine can read it as syntax; the only two
/// characters that end the quote are the `\E` pair itself, so a
/// backslash before anything else (a nested `\Q`, a `\R`) is span
/// text.
fn quote_span(
    cursor: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
    context: SpanContext,
) -> String {
    let mut span = String::new();
    while let Some((_, c)) = cursor.next() {
        if c == '\\' && cursor.peek().is_some_and(|&(_, next)| next == 'E') {
            cursor.next();
            return span;
        }
        push_literal(&mut span, c, context);
    }
    span
}

/// One character of a quoted span, in the spelling the engines read as
/// itself: whitespace in hex (an inline `(?x)` strips literal
/// whitespace, inside a character class too), ASCII punctuation
/// backslash-escaped per [`SpanContext::escapes`], every other
/// character as-is — so an inline `(?i)` before the quote still
/// case-folds the span's letters, as it does in Java.
fn push_literal(span: &mut String, c: char, context: SpanContext) {
    if c.is_whitespace() {
        let code = c as u32;
        if code <= 0xFF {
            span.push_str(&format!("\\x{code:02X}"));
        } else {
            span.push_str(&format!("\\x{{{code:X}}}"));
        }
    } else if c.is_ascii_punctuation() && context.escapes(c) {
        span.push('\\');
        span.push(c);
    } else {
        span.push(c);
    }
}

#[cfg(test)]
mod tests;
