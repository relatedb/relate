//! The fulltext query parser: Lucene-style clauses (`AND`/`OR`/`NOT`,
//! `property:term`, `"exact phrase"`, `term~N` fuzzy, `term*`/`te?m`
//! wildcard, `term^B` boost) folded into typed [`Clause`]s the scanner
//! ranks; the query text is scanned by the sibling [`scan`] module.
//!
//! The supported forms are the ones `docs/reference/cypher-syntax.md`
//! documents. Everything else Lucene accepts — grouping parentheses and
//! field groups, ranges (`[a TO b]`, `{a TO b}`), regular expressions
//! (`/re/`), the `+`/`-`/`!` clause modifiers and phrase slop
//! (`"alpha beta"~N`) — is an authored syntax error naming the offending
//! character, never a silent flat-OR reading of the words it is built from
//! (ADR-0672, ADR-0805).

mod scan;
#[cfg(test)]
mod tests;

use relate_core::Result;

use super::analyzer::{tokenize, PositionedToken};
use super::fold::fold;
use super::wildcard::Pattern;
use super::Analyzer;
use scan::{
    find_unescaped, lex, malformed, query_error, split_suffix, Fuzz, Suffix, Word, WordKind,
    CLAUSE_MODIFIERS, SUFFIX_MARKERS,
};

/// Split a word at its first unescaped `:` — the raw `field:` prefix and the
/// term after it; a word without one is all term.
fn split_field(text: &str) -> (Option<&str>, &str) {
    match find_unescaped(text, &[':']) {
        Some(at) => (Some(&text[..at]), &text[at + 1..]),
        None => (None, text),
    }
}

/// Refuse the leading forms Lucene admits and this parser does not: a
/// `+`/`-`/`!` clause modifier, and a `/re/` regular expression. Every
/// quoted or escaped syntax character travels with a leading `\` from the
/// scanner (`\+`, `\/`), so any raw leading modifier or `/` is unescaped
/// syntax.
fn refuse_leading_form(text: &str) -> Result<()> {
    if let Some(modifier) = text.chars().next().filter(|c| CLAUSE_MODIFIERS.contains(c)) {
        return Err(malformed(
            text,
            &format!(
                "a `{modifier}` clause modifier is not supported (escape with `\\{modifier}` or quote the term)"
            ),
        ));
    }
    if text.starts_with('/') {
        return Err(malformed(
            text,
            "a `/` regular-expression term is not supported (escape with `\\/` or quote the term)",
        ));
    }
    Ok(())
}

/// The most clauses one query may parse to: Lucene's default
/// `maxClauseCount`, which its boolean query enforces at build time. Each
/// fuzzy clause scans a field's whole vocabulary, each wildcard clause
/// every document's tokens, and each phrase term looks up one posting list,
/// so the clause count multiplies the work of one query; the bound is
/// checked once at parse (ADR-0578, ADR-0805).
const MAX_QUERY_CLAUSES: usize = 1024;

/// How one parsed query clause takes part in the boolean match: Lucene's
/// `Occur` flags after `AND`/`OR`/`NOT` are folded onto their neighbours.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Occur {
    Should,
    Must,
    MustNot,
}

/// One analyzed term inside an exact phrase beside its position offset from
/// the phrase's first kept term (`0` for the first, `1` for an adjacent
/// next term, larger when the analyzer dropped stop words between them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PhraseTerm {
    pub(super) term: String,
    pub(super) offset: u32,
}

/// A non-empty exact phrase: its first term beside the remaining terms in
/// query order (always at least one follower when parsed from a multi-token
/// quoted term), so downstream scheduling and scoring never index `[0]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Phrase {
    pub(super) first: PhraseTerm,
    pub(super) rest: Vec<PhraseTerm>,
}

impl Phrase {
    pub(super) fn len(&self) -> usize {
        1 + self.rest.len()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &PhraseTerm> {
        std::iter::once(&self.first).chain(&self.rest)
    }

    /// Build an exact phrase from two or more positioned tokens in ascending
    /// position order, rebasing every follower's offset relative to `first`
    /// (`first.offset == 0`). Total over its type: a phrase always carries at
    /// least two terms.
    fn from_positioned(
        first: PositionedToken,
        second: PositionedToken,
        rest: impl IntoIterator<Item = PositionedToken>,
    ) -> Self {
        let base = first.pos;
        let rest = std::iter::once(second)
            .chain(rest)
            .map(|token| {
                debug_assert!(
                    token.pos >= base,
                    "phrase token positions must be non-decreasing"
                );
                PhraseTerm {
                    term: token.term,
                    offset: token.pos - base,
                }
            })
            .collect();
        Self {
            first: PhraseTerm {
                term: first.term,
                offset: 0,
            },
            rest,
        }
    }

    /// Construct a `Phrase` fixture from `(term, offset)` pairs in ascending
    /// offset order starting at `0` — the one test builder shared across
    /// `query::tests` and `scoring::phrase`.
    #[cfg(test)]
    pub(super) fn from_test_terms(terms: &[(&str, u32)]) -> Self {
        let [first, second, rest @ ..] = terms else {
            panic!("test phrase needs at least two terms");
        };
        debug_assert_eq!(first.1, 0, "test phrase offsets must start at 0");
        let to_tok = |&(term, pos): &(&str, u32)| PositionedToken {
            term: term.to_string(),
            pos,
        };
        Self::from_positioned(to_tok(first), to_tok(second), rest.iter().map(to_tok))
    }
}

/// Which indexed terms a clause matches.
#[derive(Debug, PartialEq)]
pub(super) enum Target {
    /// Exactly this analyzed term.
    Term(String),
    /// Every indexed term within `edits` edits of `term` (`term~n`).
    Fuzzy { term: String, edits: u8 },
    /// Every indexed term the pattern matches (`term*`, `te?m`).
    Wildcard(Pattern),
    /// Exact adjacent phrase (`"alpha beta"`): at least two analyzed terms
    /// matched in order at their relative offsets within one indexed field
    /// (ADR-0805).
    Phrase(Phrase),
}

impl Target {
    /// Clause-budget weight counted against `MAX_QUERY_CLAUSES`: one per
    /// single-term, fuzzy, or wildcard clause, and `phrase.len()` per phrase
    /// clause because each phrase term looks up one posting list.
    fn clause_cost(&self) -> usize {
        match self {
            Self::Phrase(phrase) => phrase.len(),
            Self::Term(_) | Self::Fuzzy { .. } | Self::Wildcard(_) => 1,
        }
    }
}

#[derive(Debug)]
pub(super) struct Clause {
    pub(super) occur: Occur,
    /// The `property:` prefix, if the query named one (the procedure's
    /// field-filter form; a name outside the index matches nothing).
    pub(super) property: Option<String>,
    pub(super) target: Target,
    /// The `^B` multiplier on the clause's score; `1.0` when absent.
    pub(super) boost: f64,
}

/// One parsed term beside its raw pre-suffix text (for diagnostics), whether
/// it was quoted (`"..."`), and its parsed `~N`/`^B` [`Suffix`].
#[derive(Clone, Copy)]
struct ParsedTerm<'a> {
    raw: &'a str,
    text: &'a str,
    quoted: bool,
    suffix: Suffix,
}

impl ParsedTerm<'_> {
    /// Dispatch one parsed term across wildcard, fuzzy / phrase-slop, and
    /// analyzed term/phrase modes, streaming each produced [`Target`] directly
    /// into `emit` so clause-cap admission runs without an intermediate buffer
    /// (ADR-0805).
    fn emit_targets(
        &self,
        analyzer: Analyzer,
        mut emit: impl FnMut(Target) -> Result<()>,
    ) -> Result<()> {
        if Pattern::is_wildcard(self.text) {
            self.emit_wildcard(analyzer, &mut emit)
        } else if let Some(fuzz) = self.suffix.fuzzy {
            self.emit_fuzzy(fuzz, analyzer, &mut emit)
        } else {
            self.emit_terms(analyzer, &mut emit)
        }
    }

    /// Wildcard terms are lowercased, and folded under a folding analyzer
    /// (a deliberate deviation from live, which leaves them unfolded:
    /// ADR-0583) — never stemmed or stop filtered — and ignore any `~N`
    /// suffix (calibrated: `kolleg*~1` matches like `kolleg*`).
    fn emit_wildcard(
        &self,
        analyzer: Analyzer,
        emit: &mut impl FnMut(Target) -> Result<()>,
    ) -> Result<()> {
        let folded;
        let input = if analyzer.folds() {
            folded = fold(&self.text.to_lowercase());
            folded.as_str()
        } else {
            self.text
        };
        emit(Target::Wildcard(Pattern::wildcard(input)?))
    }

    /// Fuzzy terms match stored tokens (lowercased, folded only by a folding
    /// index), skipping stemming and folding (Lucene's multi-term
    /// normalisation; calibrated: `eifrém~1` still reaches `eifrem`). Raw
    /// tokenization and analyzer output can disagree on token count (CJK
    /// bigrams split one raw token; stop-word filtering shrinks raw tokens),
    /// so a quoted term spanning > 1 token under either view spells
    /// unsupported `~` phrase slop (ADR-0805).
    fn emit_fuzzy(
        &self,
        fuzz: Fuzz,
        analyzer: Analyzer,
        emit: &mut impl FnMut(Target) -> Result<()>,
    ) -> Result<()> {
        let tokens = tokenize(self.text);
        if self.quoted && (tokens.len() > 1 || analyzer.analyze_positioned(self.text).len() > 1) {
            return Err(malformed(
                self.raw,
                "a `~` phrase slop suffix is not supported",
            ));
        }
        for term in tokens {
            let edits = fuzz.edits_for(term.chars().count());
            emit(Target::Fuzzy { term, edits })?;
        }
        Ok(())
    }

    /// Emit an exact [`Phrase`] for a multi-token quoted term, or ordinary
    /// [`Target::Term`] clauses for single tokens and unquoted words
    /// (including backslash-escaped multi-token words, matching Lucene's
    /// `autoGeneratePhraseQueries = false`).
    fn emit_terms(
        &self,
        analyzer: Analyzer,
        emit: &mut impl FnMut(Target) -> Result<()>,
    ) -> Result<()> {
        let mut tokens = analyzer.analyze_positioned(self.text).into_iter();
        if self.quoted {
            let Some(first) = tokens.next() else {
                return Ok(());
            };
            if let Some(second) = tokens.next() {
                return emit(Target::Phrase(Phrase::from_positioned(
                    first, second, tokens,
                )));
            }
            return emit(Target::Term(first.term));
        }
        for token in tokens {
            emit(Target::Term(token.term))?;
        }
        Ok(())
    }
}

/// The position a query's words have reached — the one operator-placement
/// state: no word yet, a term last, or an operator last (with the occurrence
/// it imposes on the next term, and the word it was spelled as, which the
/// refusals quote).
enum Position<'w> {
    Nothing,
    Term,
    Operator { occur: Occur, word: &'w str },
}

struct Parser<'q, 'w> {
    /// The query text, for the refusals that name it.
    query: &'q str,
    analyzer: Analyzer,
    clauses: Vec<Clause>,
    /// Total clause budget consumed so far: 1 per single-term / fuzzy /
    /// wildcard clause, and `terms.len()` per phrase clause.
    clause_count: usize,
    position: Position<'w>,
}

impl Word {
    /// The `Occur` this word selects, when it is an operator: a quoted or
    /// backslash-escaped word is the characters themselves, never an
    /// operator — the one place that question is answered.
    fn operator(&self) -> Option<Occur> {
        match self.kind {
            WordKind::Plain => operator(&self.text),
            WordKind::Escaped | WordKind::Quoted => None,
        }
    }
}

/// The `Occur` an operator word selects (`AND`/`&&` → `Must`, `OR`/`||` →
/// `Should`, `NOT` → `MustNot`); `None` for an ordinary word. `!` is not an
/// operator: Lucene reads `!term` as a prohibited term, which this parser
/// rejects as an unsupported modifier rather than reading it as a lone `!`.
fn operator(word: &str) -> Option<Occur> {
    match word {
        "AND" | "&&" => Some(Occur::Must),
        "OR" | "||" => Some(Occur::Should),
        "NOT" => Some(Occur::MustNot),
        _ => None,
    }
}

/// Parse a fulltext query string into analyzer-produced clauses.
///
/// `AND`/`OR`/`NOT` (uppercase only — lowercase words stay terms, so
/// `'princess AND and NOT kingdom'` requires the token `and`) bind to
/// their neighbours the way Lucene's `Occur` flags do; juxtaposed terms
/// are `Should` (implicit OR). A malformed `~`/`^` suffix, an operator
/// without a term on each side, an empty query, and every construct the
/// module docs list as unsupported are typed syntax errors, never a stray
/// term or a flat OR.
pub(super) fn parse(query: &str, analyzer: Analyzer) -> Result<Vec<Clause>> {
    let words = lex(query)?;
    if words.is_empty() {
        return Err(query_error(query, "the query is empty"));
    }
    let words = attach_suffixes(words);
    let mut parser = Parser {
        query,
        analyzer,
        clauses: Vec::new(),
        clause_count: 0,
        position: Position::Nothing,
    };
    for word in &words {
        parser.word(word)?;
    }
    parser.finish()
}

/// Glue a detached suffix word (`term ~1`, `term ^2`, which Lucene reads
/// like `term~1`) onto the word before it. A suffix with no ordinary word
/// before it stays alone and fails as a missing term.
fn attach_suffixes(words: Vec<Word>) -> Vec<Word> {
    let mut out: Vec<Word> = Vec::with_capacity(words.len());
    for word in words {
        if word.text.starts_with(SUFFIX_MARKERS) {
            // A suffix binds to the word before it, which is never an
            // operator word.
            if let Some(last) = out.last_mut().filter(|last| last.operator().is_none()) {
                last.text.push_str(&word.text);
                continue;
            }
        }
        out.push(word);
    }
    out
}

impl<'w> Parser<'_, 'w> {
    /// End of input: every operator-placement refusal is word-level, quoting
    /// the operator, and the position carries the operator word when the
    /// query ends on one.
    fn finish(self) -> Result<Vec<Clause>> {
        if let Position::Operator { word, .. } = self.position {
            return Err(malformed(word, "an operator needs a term after it"));
        }
        Ok(self.clauses)
    }

    /// One operator word's placement: `AND`/`OR` need a term on both sides,
    /// `NOT` a term after it, and the only operator that may follow another
    /// is `NOT` after `AND`/`OR` (`alpha AND NOT beta`).
    fn place_operator(&mut self, occur: Occur, word: &'w str) -> Result<()> {
        match self.position {
            // A doubled operator has no operand between the two; the one
            // operator that may follow another is `NOT` after `AND`/`OR`.
            Position::Operator {
                occur: previous, ..
            } if !matches!(
                (previous, occur),
                (Occur::Must | Occur::Should, Occur::MustNot)
            ) =>
            {
                return Err(malformed(
                    word,
                    "an operator needs a term between it and the previous operator",
                ))
            }
            // A leading `NOT` is Lucene's exclusion-only query; a leading
            // `AND`/`OR` has no left operand.
            Position::Nothing if occur != Occur::MustNot => {
                return Err(malformed(word, "an operator needs a term before it"))
            }
            _ => {}
        }
        // Lucene folds an `AND` onto the clause before it: a preceding
        // implicit `Should` becomes `Must`.
        if occur == Occur::Must {
            if let Some(last) = self
                .clauses
                .last_mut()
                .filter(|last| last.occur == Occur::Should)
            {
                last.occur = Occur::Must;
            }
        }
        self.position = Position::Operator { occur, word };
        Ok(())
    }

    fn word(&mut self, word: &'w Word) -> Result<()> {
        if let Some(occur) = word.operator() {
            return self.place_operator(occur, &word.text);
        }
        let mut occur = match std::mem::replace(&mut self.position, Position::Term) {
            Position::Operator { occur, .. } => occur,
            Position::Nothing | Position::Term => Occur::Should,
        };
        // Every term start is judged for a leading form in the loop below;
        // a `field:` word's start is the field name, judged where it is bound.
        let (property, mut text) = split_field(&word.text);
        // The optional `field:` prefix: an empty name is malformed, and `*:`
        // names every field, like no prefix at all.
        let mut property = match property {
            Some("") => {
                return Err(malformed(
                    &word.text,
                    "a `:` field prefix needs a field name before it (escape with `\\:` or quote the term)",
                ))
            }
            Some("*") | None => None,
            Some(name) => {
                refuse_leading_form(name)?;
                Some(name)
            }
        };
        // `split_suffix` never returns an empty term, so only a `field:` with
        // nothing after it can reach the loop empty.
        if text.is_empty() {
            return Err(malformed(
                &word.text,
                "a `:` field prefix needs a term after it (escape with `\\:` or quote the term)",
            ));
        }
        // A second unescaped `:` inside the same word (e.g. `a:b:c`,
        // `title::alpha`) is malformed syntax rather than silently split.
        if find_unescaped(text, &[':']).is_some() {
            return Err(malformed(
                &word.text,
                "unexpected `:` inside a term (escape with `\\:` or quote the term)",
            ));
        }
        // Read the text once: the term and its `~N`/`^B` suffix, then any
        // remainder as its own word. Text left after a fuzzy suffix that is
        // not a `^` boost starts a new word (`term~1x` is a bare `~` plus the
        // term `1x`, as Lucene's lexer reads it): it is its own implicit-OR
        // clause, with no field and unquoted (the quoted segment ended before
        // the `~` suffix).
        let mut quoted = word.kind == WordKind::Quoted;
        loop {
            refuse_leading_form(text)?;
            let (term, suffix, remainder) = split_suffix(text)?;
            let parsed = ParsedTerm {
                raw: text,
                text: term,
                quoted,
                suffix,
            };
            self.push_target(occur, property, parsed)?;
            let Some(rest) = remainder else { return Ok(()) };
            occur = Occur::Should;
            property = None;
            quoted = false;
            text = rest;
        }
    }

    /// Append one parsed clause after checking the `MAX_QUERY_CLAUSES` cap.
    /// The one place clauses enter `self.clauses`, so the bound holds before
    /// an oversized term or phrase can allocate past it.
    fn push_clause(&mut self, clause: Clause) -> Result<()> {
        let cost = clause.target.clause_cost();
        if self.clause_count + cost > MAX_QUERY_CLAUSES {
            return Err(query_error(
                self.query,
                &format!("more than {MAX_QUERY_CLAUSES} clauses"),
            ));
        }
        self.clause_count += cost;
        self.clauses.push(clause);
        Ok(())
    }

    /// Push one term's targets, bounded by the clause cap.
    fn push_target(
        &mut self,
        occur: Occur,
        property: Option<&str>,
        term: ParsedTerm<'_>,
    ) -> Result<()> {
        let boost = term.suffix.boost;
        term.emit_targets(self.analyzer, |target| {
            self.push_clause(Clause {
                occur,
                property: property.map(str::to_string),
                target,
                boost,
            })
        })
    }
}
