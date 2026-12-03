//! The compiled-pattern cache behind `=~` (LABS-1478) and
//! `string.regexReplace` (REL8-618), and the engine choice beside it
//! (ADR-0763).
//!
//! A regex compile costs microseconds to tens of microseconds; the match it
//! feeds costs tens of nanoseconds. `WHERE n.name =~ $p` used to compile on
//! every row. Compilation is a pure function of the pattern text — no row,
//! no snapshot, no clock — so the memo needs no stage scope: a small
//! per-thread table of recently used patterns, found by comparing the
//! pattern text itself (a short memcmp, no hash of the input, which would
//! cost as much as it saves). The "key" is the one constant a statement
//! binds.
//!
//! An invalid pattern is never cached: every evaluation that reaches it
//! fails exactly as before. A pattern whose program is past the cached
//! budget is remembered as such (no program retained), so it skips the
//! failed budgeted compile and pays only the one default-limit compile.
//!
//! Two engines serve the one Java dialect (ADR-0763): the `regex`
//! crate's automata for every pattern without lookaround or
//! backreferences, and a bounded backtracking engine for the ones with
//! — the choice a pure function of the pattern text, so the cache key
//! never changes.

use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt;
use std::num::NonZeroUsize;

use crate::eval::regex_dialect::{java_defaults, ClassEscape, Dialect, Engine};
use crate::recency::RecencySlots;

use regex::{Regex, RegexBuilder};
use relate_core::{Error, Result};

/// Longest pattern text that is cached.
const MAX_CACHED_PATTERN_BYTES: usize = 1024;
/// Compiled-program budget for a cached pattern: it bounds both the compiled
/// NFA and the lazy-DFA match cache (which defaults to 2 MiB per pattern),
/// so the eight cached patterns a connection thread can pin after the
/// statement stay within a few MiB.
const MAX_CACHED_PROGRAM_BYTES: usize = 256 * 1024;

/// The backtracking engine's budget, on every compile it serves —
/// cached or not, a refusal is a property of the match, never of the
/// cache. One million is the engine's own default: its worst-case
/// single attempt is roughly 20–80 ms of release work, so the
/// per-match cancellation sample in the replace loop bounds a
/// statement's overshoot past its deadline to one negligible attempt
/// (ADR-0763) — a smaller budget would refuse workaday patterns, a
/// larger one would hold a worker past the deadline between samples.
const BACKTRACK_LIMIT: usize = 1_000_000;

/// Patterns kept per thread. A statement binds a handful of `=~` patterns;
/// past this the oldest is dropped, so a stream of distinct dynamic
/// patterns costs one compile each, as before, and never grows the table.
const CACHED_PATTERNS: usize = 8;

#[cfg(test)]
mod tests;

/// The compiled-pattern table: one bounded-recency [`RecencySlots`]
/// over the repo's shared policy — the back holds the recently used
/// pattern, the front is the eviction victim — carrying this cache's
/// own slot type; recency and eviction live in the shared table, never
/// here.
struct PatternCache(RecencySlots<Slot>);

/// One cached pattern: the key (pattern text and mode) and what the table
/// knows about it.
struct Slot {
    pattern: Box<str>,
    mode: Mode,
    entry: Entry,
}

impl Slot {
    /// Whether this slot is the one for `pattern` compiled under `mode`.
    fn matches(&self, pattern: &str, mode: Mode) -> bool {
        self.mode == mode && &*self.pattern == pattern
    }
}

/// How a cached pattern is spelled to its engine: the same pattern
/// text compiles to two different programs, so the mode is part of the key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::eval) enum Mode {
    /// `=~`: a whole-string match, the pattern wrapped in anchors.
    Anchored,
    /// `string.regexReplace`: the pattern as written, searched anywhere.
    Search,
}

impl Mode {
    /// Every mode, beside the declaration so a new variant grows the
    /// table here rather than leaving a test quietly sampling a subset.
    #[cfg(test)]
    const ALL: [Mode; 2] = [Mode::Anchored, Mode::Search];
}

/// What the table knows about a pattern.
enum Entry {
    /// The compiled program, within the cached budget.
    Compiled(Program),
    /// Valid, but past the cached budget: answered by an uncached
    /// default-limit compile, remembered so the budgeted attempt is not
    /// repeated on every evaluation.
    OverBudget,
}

impl PatternCache {
    /// The refreshed entry for `pattern` — recency moves it to the back —
    /// or `None` when the table holds no such pattern. The caller owns the
    /// match, so this API never takes the subject text.
    fn hit(&mut self, pattern: &str, mode: Mode) -> Option<&Entry> {
        self.0
            .hit(|slot| slot.matches(pattern, mode))
            .map(|slot| &slot.entry)
    }

    /// A newly classified pattern takes the back; a full table first drops
    /// its least recently used front entry.
    fn insert(&mut self, pattern: &str, mode: Mode, entry: Entry) {
        // A pattern slot carries nothing to refund on eviction — the
        // evicted program's teardown is its drop.
        let _ = self.0.insert(Slot {
            pattern: pattern.into(),
            mode,
            entry,
        });
    }
}

thread_local! {
    static COMPILED: RefCell<PatternCache> =
        const {
            RefCell::new(PatternCache(RecencySlots::new(
                NonZeroUsize::new(CACHED_PATTERNS).expect("a non-zero cache cap"),
            )))
        };
}

/// The one authored rejection an invalid `=~` pattern reports — 22N11, an
/// invalid-argument data exception — spelled once so the crates' own error
/// types never cross this module's seam.
fn invalid_regex() -> Error {
    Error::argument_error("invalid regular expression")
}

/// The one authored refusal for a match the backtracking engine's budget
/// will not finish (ADR-0763): the pattern is valid — this is an
/// execution refusal, never the invalid-pattern error.
pub(in crate::eval) fn backtrack_refused(error: fancy_regex::Error) -> Error {
    match &error {
        fancy_regex::Error::RuntimeError(fancy_regex::RuntimeError::BacktrackLimitExceeded) => {
            Error::execution(format!(
                "regex backtracking limit exceeded: limit={BACKTRACK_LIMIT}"
            ))
        }
        fancy_regex::Error::RuntimeError(fancy_regex::RuntimeError::StackOverflow) => {
            Error::execution("regex backtracking stack exceeded")
        }
        // The engine's error enum is open; a future runtime refusal keeps
        // this channel and carries its own text.
        _ => Error::execution(format!("regex backtracking engine refused: {error}")),
    }
}

/// One compiled pattern, on whichever engine its constructs need
/// (ADR-0763). Both engines serve both modes from this one type; the
/// choice is a pure function of the pattern text, so the cache key
/// never changes.
pub(in crate::eval) enum Program {
    /// The `regex` crate: linear-time automata, the engine every
    /// pattern without lookaround or backreferences keeps.
    Automata(Regex),
    /// The bounded backtracking engine: the same dialect, the
    /// constructs the automata cannot express, and a backtracking
    /// budget whose refusal is a typed error.
    Backtrack(fancy_regex::Regex),
}

impl Program {
    /// Whether `text` matches, the one match question `=~` asks — the
    /// seam that owns the refusal mapping (a mid-match budget refusal
    /// is an execution error here, never the invalid-pattern error the
    /// compile channel reports). The automata engine cannot fail
    /// mid-match; the backtracking engine can.
    fn is_match(&self, text: &str) -> Result<bool> {
        match self {
            Program::Automata(re) => Ok(re.is_match(text)),
            Program::Backtrack(re) => re.is_match(text).map_err(backtrack_refused),
        }
    }

    /// Every match's captures over `input`, in match order — the seam
    /// that owns the engines' iteration difference (ADR-0763): the
    /// automata engine's iteration cannot fail, the backtracking
    /// engine's can refuse at its budget mid-stream, and that refusal
    /// reaches the caller as the authored execution error, never a
    /// silent stop.
    pub(in crate::eval) fn captures<'t>(&self, input: &'t str) -> MatchIter<'_, 't> {
        match self {
            Program::Automata(re) => MatchIter::Automata(re.captures_iter(input)),
            Program::Backtrack(re) => MatchIter::Backtrack(re.captures_iter(input)),
        }
    }

    /// Whether the pattern declared a group under `name` — the one
    /// match over the engine union, the replacement grammar's name
    /// table.
    pub(in crate::eval) fn declares(&self, name: &str) -> bool {
        match self {
            Program::Automata(re) => re.capture_names().any(|declared| declared == Some(name)),
            Program::Backtrack(re) => re.capture_names().any(|declared| declared == Some(name)),
        }
    }

    /// The pattern's group count, group 0 included.
    pub(in crate::eval) fn group_count(&self) -> usize {
        match self {
            Program::Automata(re) => re.captures_len(),
            Program::Backtrack(re) => re.captures_len(),
        }
    }
}

/// The two engines' capture sets behind one type, the item
/// [`MatchIter`] yields — and the one match over that union: the
/// whole-match span and group text are answered here, never re-split
/// at the grammar's side.
pub(in crate::eval) enum EngineCaptures<'t> {
    /// The automata engine's captures.
    Automata(regex::Captures<'t>),
    /// The backtracking engine's captures.
    Backtrack(fancy_regex::Captures<'t, str>),
}

impl<'t> EngineCaptures<'t> {
    /// The whole match's byte span — the emission cursor advances on
    /// it.
    pub(in crate::eval) fn whole_span(&self) -> (usize, usize) {
        let span = match self {
            EngineCaptures::Automata(captures) => captures
                .get(0)
                .map(|matched| (matched.start(), matched.end())),
            EngineCaptures::Backtrack(captures) => captures
                .get(0)
                .map(|matched| (matched.start(), matched.end())),
        };
        span.expect("a match always has capture group 0")
    }

    /// The text of group `index`, `None` when it did not participate.
    pub(in crate::eval) fn group(&self, index: usize) -> Option<&'t str> {
        match self {
            EngineCaptures::Automata(captures) => {
                captures.get(index).map(|matched| matched.as_str())
            }
            EngineCaptures::Backtrack(captures) => {
                captures.get(index).map(|matched| matched.as_str())
            }
        }
    }

    /// The text of the group declared under `name`, `None` when it did
    /// not participate.
    pub(in crate::eval) fn named(&self, name: &str) -> Option<&'t str> {
        match self {
            EngineCaptures::Automata(captures) => {
                captures.name(name).map(|matched| matched.as_str())
            }
            EngineCaptures::Backtrack(captures) => {
                captures.name(name).map(|matched| matched.as_str())
            }
        }
    }
}

/// The two engines' capture iterators behind one item type: the
/// match's captures, or the backtracking engine's mid-stream refusal —
/// already the authored execution error.
pub(in crate::eval) enum MatchIter<'p, 't> {
    /// The automata engine's iterator.
    Automata(regex::CaptureMatches<'p, 't>),
    /// The backtracking engine's iterator.
    Backtrack(fancy_regex::CaptureMatches<'p, 't, str>),
}

impl<'p, 't> Iterator for MatchIter<'p, 't> {
    type Item = Result<EngineCaptures<'t>>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            MatchIter::Automata(iter) => iter
                .next()
                .map(|captures| Ok(EngineCaptures::Automata(captures))),
            MatchIter::Backtrack(iter) => iter.next().map(|captures| {
                captures
                    .map(EngineCaptures::Backtrack)
                    .map_err(backtrack_refused)
            }),
        }
    }
}

/// Why a pattern cannot compile: the dialect rejected a spelling Java
/// refuses, or an engine refused the build. The display text keeps the
/// callers' existing messages their shape — `InvalidRegex: <engine's
/// own text>` for the replace path.
#[derive(Debug)]
pub(in crate::eval) enum PatternError {
    /// A spelling the Java dialect itself refuses (ADR-0763): an
    /// escape that is legal at the top of a pattern but not inside a
    /// character class.
    Dialect(ClassEscape),
    /// The automata engine refused the build.
    Automata(regex::Error),
    /// The backtracking engine refused the build.
    Backtrack(fancy_regex::Error),
}

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PatternError::Dialect(escape) => escape.fmt(f),
            PatternError::Automata(error) => error.fmt(f),
            PatternError::Backtrack(error) => error.fmt(f),
        }
    }
}

/// What running a program can fail with, one channel so each caller
/// unwraps once and maps by variant: the pattern never compiled, or
/// the use refused at match time.
#[derive(Debug)]
pub(in crate::eval) enum UseError {
    /// The pattern is invalid — the callers' invalid-regex class, the
    /// reason carried for the caller that names it.
    Invalid(PatternError),
    /// The use refused at runtime: a backtracking budget refusal or a
    /// cancellation, already the authored execution error.
    Use(Error),
}

impl UseError {
    /// The one invalid-pattern mapping (ADR-0763): the 22N11 class
    /// every caller reports, the runtime refusal passing through
    /// untouched. The replace path's `InvalidRegex:` channel is the
    /// deliberate second spelling — stated here so the two can never
    /// drift silently apart.
    pub(in crate::eval) fn into_error(self) -> Error {
        match self {
            UseError::Invalid(_) => invalid_regex(),
            UseError::Use(error) => error,
        }
    }
}

/// The one anchored spelling of a pattern: `=~` is a whole-string match
/// (the reference engine's `Pattern.matches`), not a substring search —
/// `'21_val' =~ '1_.*'` is false. The non-capturing group keeps an alternation (`a|b`)
/// inside the anchors.
fn anchored(pattern: &str) -> String {
    format!("^(?:{pattern})$")
}

/// The source a pattern compiles from under `mode`, with the engine its
/// constructs need: the Java dialect's reading of the pattern — its
/// own rejection surfaced as the invalid-pattern error — in the
/// spelling `mode` needs.
fn dialect(pattern: &str, mode: Mode) -> std::result::Result<Dialect<'_>, PatternError> {
    let read = java_defaults(pattern).map_err(PatternError::Dialect)?;
    let source = match mode {
        Mode::Anchored => Cow::Owned(anchored(&read.source)),
        Mode::Search => read.source,
    };
    Ok(Dialect {
        source,
        engine: read.engine,
    })
}

/// Why a build refused: the pattern is invalid (never cached), or its
/// program is past the budget it ran under — a budget is retryable at
/// the engines' default limits, so the pattern may still be valid
/// there.
enum Refusal {
    Invalid(PatternError),
    PastLimits(PatternError),
}

impl Refusal {
    /// The refusal's own error — the default limits' last word, and
    /// the invalid case's reason everywhere.
    fn into_error(self) -> PatternError {
        match self {
            Refusal::Invalid(error) | Refusal::PastLimits(error) => error,
        }
    }
}

/// Whether a backtracking-engine build error is a size refusal the
/// default limits could recover from — one half of the ladder's one
/// size question, the automata half spelled by
/// [`compiled_too_big`]. The engine's error type does not separate a
/// delegate size refusal from its other build refusals (the inner
/// build error's kind is private to `regex-automata`), so this
/// predicate takes the broader class — safe, because a budgeted
/// build's retry at the default limits is what decides: a non-size
/// refusal fails there the same way and is reported invalid, never
/// cached. A parse error never reaches either predicate — it is an
/// invalid pattern whatever the budget.
fn over_budget(error: &fancy_regex::Error) -> bool {
    matches!(
        error,
        fancy_regex::Error::CompileError(compiled)
            if matches!(
                &**compiled,
                fancy_regex::CompileError::InnerError(_)
                    | fancy_regex::CompileError::PatternTooComplex
            )
    )
}

/// Whether an automata-engine build error is a size refusal: the exact
/// `CompiledTooBig` variant — this engine's error type does separate
/// the size refusal, so the predicate takes exactly it.
fn compiled_too_big(error: &regex::Error) -> bool {
    matches!(error, regex::Error::CompiledTooBig(_))
}

/// The one compile ladder (ADR-0763): route on the dialect's engine,
/// build on it under `budget` — the cached program budget bounding
/// what a cached pattern retains, or `None` for the engines' own
/// defaults. The routing and both builders exist exactly here — the
/// callers choose a budget, never engines. The backtracking budget
/// applies to every build it serves, cached or not: a refusal is a
/// property of the match, never of the cache.
fn build(dialect: &Dialect<'_>, budget: Option<usize>) -> std::result::Result<Program, Refusal> {
    // Whether a size refusal is retryable: a budget's presence is that
    // fact, asked once — the default limits are the last word, so a
    // size refusal there is an invalid pattern.
    let retryable = budget.is_some();
    match dialect.engine {
        Engine::Backtrack => {
            let mut builder = fancy_regex::RegexBuilder::new(&dialect.source);
            builder.backtrack_limit(BACKTRACK_LIMIT);
            if let Some(budget) = budget {
                builder
                    .delegate_size_limit(budget)
                    .delegate_dfa_size_limit(budget);
            }
            match builder.build() {
                Ok(re) => Ok(Program::Backtrack(re)),
                Err(error) if retryable && over_budget(&error) => {
                    Err(Refusal::PastLimits(PatternError::Backtrack(error)))
                }
                Err(error) => Err(Refusal::Invalid(PatternError::Backtrack(error))),
            }
        }
        Engine::Automata => {
            let mut builder = RegexBuilder::new(&dialect.source);
            if let Some(budget) = budget {
                // The matcher's lazy-DFA cache would otherwise default to
                // 2 MiB per cached pattern; bounded here so a cached program's
                // total retention matches the budget above. A cache that
                // outgrows it falls back to the slower NFA engine — never a
                // wrong answer, never a build failure.
                builder.size_limit(budget).dfa_size_limit(budget);
            }
            match builder.build() {
                Ok(re) => Ok(Program::Automata(re)),
                Err(error) if retryable && compiled_too_big(&error) => {
                    Err(Refusal::PastLimits(PatternError::Automata(error)))
                }
                Err(error) => Err(Refusal::Invalid(PatternError::Automata(error))),
            }
        }
    }
}

/// The one default-limit compile for a pattern the table cannot keep —
/// too long to store, or past the cached program budget — used, never
/// stored.
fn uncached<R>(
    pattern: &str,
    mode: Mode,
    use_program: impl FnOnce(&Program) -> Result<R>,
) -> std::result::Result<R, UseError> {
    let read = dialect(pattern, mode).map_err(UseError::Invalid)?;
    let program = build(&read, None).map_err(|refusal| UseError::Invalid(refusal.into_error()))?;
    use_program(&program).map_err(UseError::Use)
}

/// Runs `use_program` on the compiled program for `pattern` under `mode`,
/// compiling it once into the per-thread table when it fits the budget.
/// A fallible use is flattened into the one error channel, so each
/// caller unwraps once and maps by variant.
pub(in crate::eval) fn with_program<R>(
    pattern: &str,
    mode: Mode,
    use_program: impl FnOnce(&Program) -> Result<R>,
) -> std::result::Result<R, UseError> {
    // The admission rule first: a pattern too long to keep never consults
    // the table (it can never be in it).
    if pattern.len() > MAX_CACHED_PATTERN_BYTES {
        return uncached(pattern, mode, use_program);
    }
    COMPILED.with(|cache| {
        match cache.borrow_mut().hit(pattern, mode) {
            Some(Entry::Compiled(program)) => return use_program(program).map_err(UseError::Use),
            Some(Entry::OverBudget) => return uncached(pattern, mode, use_program),
            None => {}
        }
        let read = dialect(pattern, mode).map_err(UseError::Invalid)?;
        match build(&read, Some(MAX_CACHED_PROGRAM_BYTES)) {
            Ok(program) => {
                let used = use_program(&program).map_err(UseError::Use);
                cache
                    .borrow_mut()
                    .insert(pattern, mode, Entry::Compiled(program));
                used
            }
            // Past the cached budget: the default limits decide first —
            // only a pattern they can build is remembered over budget,
            // so one they refuse stays out of the table like any
            // invalid pattern, and the budgeted attempt is not
            // repeated either way.
            Err(Refusal::PastLimits(_)) => match build(&read, None) {
                Ok(program) => {
                    cache.borrow_mut().insert(pattern, mode, Entry::OverBudget);
                    use_program(&program).map_err(UseError::Use)
                }
                Err(refusal) => Err(UseError::Invalid(refusal.into_error())),
            },
            // An invalid pattern fails exactly as before, never cached.
            Err(Refusal::Invalid(error)) => Err(UseError::Invalid(error)),
        }
    })
}

/// Whether `text` matches `pattern` as a whole string.
pub(in crate::eval) fn regex_is_match(text: &str, pattern: &str) -> Result<bool> {
    with_program(pattern, Mode::Anchored, |program| program.is_match(text))
        .map_err(UseError::into_error)
}
