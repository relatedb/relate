//! The parser's clause-level side-effect flags: the label-mixing and
//! quantifier-form accumulators a pattern parse can set, kept as one
//! `Copy` field on `Parser` (`Parser::side_effects`) so a speculative
//! probe snapshots and restores them by plain assignment
//! ([`Parser::probe`](super::Parser::probe)) and the clause-start reset
//! is a single `Default::default()` (plus [`ClauseLocalState`]'s
//! per-clause reset for nested clauses). Home of the accumulator types
//! and the monotonic delta vocabulary the speculation tree cache
//! replays ([`PatternSideEffectFlags::delta_from`] /
//! [`PatternSideEffectFlags::absorb`]).

use super::Parser;
use crate::ParseResult;

/// The clause-local side-effect state: the accumulators whose reader
/// decides on **one literal clause's own parse** -- the two spec-form
/// facts `parse_insert`'s single rejection reads (a pattern-position
/// colon-conjunction is never allowed in INSERT, and neither is a
/// parenthesised label-expression group), and the two quantifier-mixing
/// accumulators (checked per clause by `check_quantifier_mixing`). One
/// group, one discipline, stated once:
///
/// - reset at the start of **every** clause, nested included
///   ([`PatternSideEffectFlags::reset_clause_local`], called by
///   `parse_clause_at_current_depth`'s nested branch -- the outer branch
///   re-defaults the whole flags value), so no earlier clause of the
///   same subquery scope can feed them;
/// - saved and restored around every nested pattern context
///   (`Parser::with_subquery_body_isolated`,
///   `Parser::with_pattern_comprehension_body`), so an `EXISTS {}` /
///   `COUNT {}` / `COLLECT {}` body or a pattern comprehension's inner
///   pattern -- parsed in the middle of the enclosing clause's own
///   pattern -- neither feeds nor erases the enclosing clause's facts;
/// - carried as one `Copy` value by the speculation replay
///   ([`Self::delta_from`] / [`Self::absorb`]): every member is
///   monotone, carries the difference, and replays by union.
///
/// A field joins this group -- never a hand-maintained reset or
/// isolation list elsewhere. The scope-carried accumulators a subquery
/// body's clauses deliberately bubble into (read/write label mixing)
/// stay on [`PatternSideEffectFlags`], outside the group.
#[derive(Default, Clone, Copy)]
pub(super) struct ClauseLocalState {
    /// True if a legacy colon-conjunction (`:A:B`) was parsed in a
    /// **pattern-position label/type spec** of the clause currently
    /// being parsed -- the node pattern's label spec or the
    /// relationship bracket's type spec, the two call sites that promote
    /// a spec's returned fact here. A CREATE-only spelling in that
    /// position, which INSERT rejects. A chain inside a label predicate
    /// reached through the expression grammar (a property map's
    /// `n1:A:B` value) never lands here: it is not a specification.
    pub(super) saw_legacy_conjunction: bool,
    /// True if a parenthesized label-expression group (`(A:B)`, `(A&B)`,
    /// ...) was parsed in a **pattern-position label/type spec** of the
    /// clause currently being parsed -- the same two call sites. The
    /// other CREATE-only form in that position, which INSERT rejects. A
    /// label predicate reached through the expression grammar (a
    /// property map's `n1:(Movie)` value) never lands here at all: it
    /// is not a specification, and its grouping is legal in INSERT like
    /// in every other clause.
    pub(super) saw_paren_group: bool,
    /// The quantifier forms seen anywhere in the clause currently being
    /// parsed. Neo4j rejects mixing the pre-GPM bracket quantifier
    /// (`[*min..max]`, including a bare `[*]`) with a GPM postfix/QPP
    /// quantifier (`->+`, `->*`, `->{m,n}`, `((...)...){m,n}`) *within the
    /// same clause* -- but not across separate clauses/statements (CIP-40
    /// quantifier-mixing.feature scenario 9 vs scenario 10), checked by
    /// [`Self::quantifier_mixing`] / `check_quantifier_mixing`.
    pub(super) quantifiers: QuantifierForms,
    /// Quantifier forms seen inside pattern comprehensions of the clause
    /// currently being parsed (accumulated across all of its
    /// comprehensions, including nested ones through
    /// [`Self::fold_pattern_context`]). A comprehension's inner pattern
    /// is its own pattern context: its quantifier forms never combine
    /// with the clause's own (a legacy `[:R*1..2]` inside a
    /// comprehension nested in a quantified path pattern's WHERE is
    /// legal, Neo4j QuantifiedPathPatternAcceptance "Pattern
    /// comprehension containing a variable-length relationship inside a
    /// QPP is allowed"), but two comprehensions in the same clause still
    /// combine with each other (CIP-40
    /// label-expression-mixing.feature scenario 13,
    /// quantifier-mixing.feature scenario 10) -- so these are a separate
    /// accumulator, checked separately from [`Self::quantifiers`].
    pub(super) comprehension_quantifiers: QuantifierForms,
}

impl ClauseLocalState {
    /// The transport twin of [`PatternSideEffectFlags::delta_from`]:
    /// every member is monotone and carries the difference
    /// (`after` minus `before`), replayed by [`Self::absorb`]'s union.
    pub(super) fn delta_from(before: &Self, after: &Self) -> Self {
        Self {
            saw_legacy_conjunction: after.saw_legacy_conjunction && !before.saw_legacy_conjunction,
            saw_paren_group: after.saw_paren_group && !before.saw_paren_group,
            quantifiers: QuantifierForms::difference(&before.quantifiers, &after.quantifiers),
            comprehension_quantifiers: QuantifierForms::difference(
                &before.comprehension_quantifiers,
                &after.comprehension_quantifiers,
            ),
        }
    }

    /// The transport twin of [`PatternSideEffectFlags::absorb`]: every
    /// member unions.
    pub(super) fn absorb(&mut self, delta: &Self) {
        self.saw_legacy_conjunction |= delta.saw_legacy_conjunction;
        self.saw_paren_group |= delta.saw_paren_group;
        self.quantifiers.absorb(delta.quantifiers);
        self.comprehension_quantifiers
            .absorb(delta.comprehension_quantifiers);
    }

    /// The INSERT spec-form rejection this clause-local state carries,
    /// if any: the two CREATE-only spellings a pattern's own label/type
    /// spec must not use. The one reader is `parse_insert`, whose single
    /// rejection branch reads this -- both facts through the same scope,
    /// the clause-local group.
    pub(super) fn insert_spec_rejection(&self) -> Option<&'static str> {
        if self.saw_legacy_conjunction {
            return Some(
                "42I54: Colon ':' conjunction is not allowed in INSERT. Use CREATE or conjunction with ampersand '&' instead.",
            );
        }
        if self.saw_paren_group {
            return Some("42I06: Invalid input '(', expected an identifier.");
        }
        None
    }

    /// The quantifier-mixing rejection this clause-local state carries,
    /// if any: the same authored message for either accumulator, the
    /// quantifier twin of [`LabelMixFlags::mixing`]'s shape. Read per
    /// clause by `check_quantifier_mixing` and by the subquery-body
    /// isolation.
    pub(super) fn quantifier_mixing(&self) -> Option<&'static str> {
        let mixed = self.quantifiers.mixed() || self.comprehension_quantifiers.mixed();
        mixed.then_some(
            "MixedQuantifiers: cannot mix the legacy bracket-syntax variable-length quantifier with a GPM postfix/QPP quantifier within the same clause",
        )
    }

    /// Folds a nested pattern context's body state back into this
    /// enclosing clause-local state: the quantifier members bubble into
    /// `comprehension_quantifiers` (two comprehensions of one clause --
    /// or a comprehension nested inside another's map expression --
    /// combine that way), and the spec-form facts drop (the body's
    /// pattern is not the enclosing clause's own). The one fold-back
    /// rule for nested pattern contexts, stated beside the fields it
    /// names.
    pub(super) fn fold_pattern_context(&mut self, body: &Self) {
        self.comprehension_quantifiers.absorb(body.quantifiers);
        self.comprehension_quantifiers
            .absorb(body.comprehension_quantifiers);
    }
}

/// The clause-level side-effect flags a pattern parse can set. Kept as one
/// `Copy` field on `Parser` (`Parser::side_effects`) so a speculative
/// `parse_pattern_path` probe snapshots and restores them by plain
/// assignment (see `pattern_comprehension_follows_equals`), and the
/// clause-start reset is a single `Default::default()` (plus the
/// [`ClauseLocalState`] group's per-clause reset for nested clauses).
#[derive(Default, Clone, Copy)]
pub(super) struct PatternSideEffectFlags {
    /// The clause-local group ([`ClauseLocalState`]): the accumulators
    /// whose reader decides on one literal clause's own parse, reset at
    /// every clause start and isolated from subquery-expression bodies.
    pub(super) clause_local: ClauseLocalState,
    /// The label-mixing forms seen by the read clauses accumulated in the
    /// current scope. Neo4j keeps the read side (MATCH/WITH/RETURN label
    /// predicates) and the write side (CREATE/INSERT; MERGE counts as both)
    /// apart: inside one `CALL { … }` body `MATCH (n:A:B)` followed by
    /// `CREATE (m IS B)` is legal, while two MATCHes (or a MERGE and a
    /// CREATE) mixing the forms are not. See `PatternSideEffectFlags::read_labels`.
    pub(super) read_labels: LabelMixFlags,
    /// The write side of the split described on [`Self::read_labels`].
    pub(super) write_labels: LabelMixFlags,
}

impl PatternSideEffectFlags {
    /// Resets the clause-local group ([`Self::clause_local`]) -- the
    /// accumulators whose reader decides on one literal clause's own
    /// parse -- so no earlier clause of the same subquery scope can feed
    /// them. Called by `parse_clause_at_current_depth`'s nested branch;
    /// the outer branch re-defaults the whole flags value. The
    /// scope-carried fields (`read_labels`, `write_labels`) deliberately
    /// keep their values.
    pub(super) fn reset_clause_local(&mut self) {
        self.clause_local = ClauseLocalState::default();
    }

    /// The side-effect delta of a parse that ran from `before` to
    /// `after`, for replay by a later parse of the same tokens
    /// ([`Self::absorb`]). The monotone fields carry the difference
    /// (`after` minus `before`, `LabelMixFlags::difference`); the
    /// clause-local group replays through its own
    /// [`ClauseLocalState::delta_from`], every member the same way.
    /// (`label_mix_target` is not one of these fields — the clause
    /// dispatcher owns it on the parser, and pattern parsing never
    /// changes it.)
    pub(super) fn delta_from(before: &Self, after: &Self) -> Self {
        Self {
            clause_local: ClauseLocalState::delta_from(&before.clause_local, &after.clause_local),
            read_labels: LabelMixFlags::difference(&before.read_labels, &after.read_labels),
            write_labels: LabelMixFlags::difference(&before.write_labels, &after.write_labels),
        }
    }

    /// Replays a footprint into the current accumulators (the commit-side
    /// twin of [`Self::delta_from`]). The monotone fields union — the
    /// parse's forms join whatever the context already holds; the
    /// clause-local group replays through its own
    /// [`ClauseLocalState::absorb`].
    pub(super) fn absorb(&mut self, delta: &Self) {
        self.clause_local.absorb(&delta.clause_local);
        self.read_labels.union_with(delta.read_labels);
        self.write_labels.union_with(delta.write_labels);
    }
}

/// The two quantifier syntaxes whose mixing Neo4j rejects within one clause.
#[derive(Default, Clone, Copy)]
pub(super) struct QuantifierForms {
    /// A legacy bracket-syntax variable-length quantifier (`[*min..max]`).
    pub(super) legacy_bracket: bool,
    /// A GPM postfix or QPP quantifier.
    pub(super) gpm_form: bool,
}

impl QuantifierForms {
    pub(super) fn mixed(self) -> bool {
        self.legacy_bracket && self.gpm_form
    }

    /// Folds another accumulator's forms into this one.
    pub(super) fn absorb(&mut self, other: Self) {
        self.legacy_bracket |= other.legacy_bracket;
        self.gpm_form |= other.gpm_form;
    }

    /// The difference another accumulator's forms carry over this one
    /// (`after` minus `before`, the [`LabelMixFlags::difference`]
    /// spelling, for the quantifier forms).
    pub(super) fn difference(before: &Self, after: &Self) -> Self {
        Self {
            legacy_bracket: after.legacy_bracket && !before.legacy_bracket,
            gpm_form: after.gpm_form && !before.gpm_form,
        }
    }
}

/// The three label-expression forms whose mixing Neo4j rejects within one
/// clause (CIP-14/CIP-40).
#[derive(Default, Clone, Copy)]
pub(super) struct LabelMixFlags {
    /// A legacy multi-label colon-conjunction (`:A:B`).
    pub(super) legacy_conjunction: bool,
    /// A GQL label-expression symbol (`&`, `!`, `%`, a grouping paren, or
    /// `|` on a node).
    pub(super) gql_symbol: bool,
    /// A pattern-position `IS` label/type introducer (`(n IS A)`,
    /// `-[IS R]->`), even without any GQL symbol beside it.
    pub(super) is_introducer: bool,
}

impl LabelMixFlags {
    /// Bit-union: folds another accumulator's forms into this one (the
    /// [`QuantifierForms::absorb`] spelling, for the label flags).
    pub(super) fn union_with(&mut self, other: Self) {
        self.legacy_conjunction |= other.legacy_conjunction;
        self.gql_symbol |= other.gql_symbol;
        self.is_introducer |= other.is_introducer;
    }

    /// The difference another accumulator's forms carry over this one
    /// (`after` minus `before`) -- the delta side of
    /// [`Self::union_with`], one home for the field-by-field rule the
    /// `delta_from` transports spell.
    pub(super) fn difference(before: &Self, after: &Self) -> Self {
        Self {
            legacy_conjunction: after.legacy_conjunction && !before.legacy_conjunction,
            gql_symbol: after.gql_symbol && !before.gql_symbol,
            is_introducer: after.is_introducer && !before.is_introducer,
        }
    }

    /// The rejection this set of forms triggers, if any. The GQL-symbol rule
    /// is reported before the `IS` rule, matching the reference engine's
    /// 42I10-before-42I29 precedence.
    pub(super) fn mixing(&self) -> Option<&'static str> {
        if self.legacy_conjunction && self.gql_symbol {
            return Some(
                "InvalidLabelExpression: mixing label expression symbols (|, &, !, and %) with colon (:) between labels is not allowed",
            );
        }
        if self.legacy_conjunction && self.is_introducer {
            return Some(
                "MixedIsAndColonConjunction: cannot mix the IS introducer with colon-conjunction within the same clause",
            );
        }
        None
    }
}

/// Which accumulator(s) the label forms of the clause being parsed feed.
/// Neo4j keeps read clauses and write clauses apart when combining the forms
/// across the clauses of one subquery scope; MERGE is both, and a label
/// specification written by SET/REMOVE never joins either side.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum LabelMixTarget {
    #[default]
    None,
    Read,
    Write,
    Both,
}

impl<'a> Parser<'a> {
    /// Runs `body` with the clause-local group isolated from the
    /// enclosing clause: a nested pattern context's body -- a subquery
    /// expression's body (`EXISTS { ... }`, `COUNT { ... }`,
    /// `COLLECT { ... }`, either grammar form) -- is not part of the
    /// enclosing pattern, so the facts its own pattern and clauses parse
    /// must neither feed nor erase the enclosing clause's clause-local
    /// state. The body starts from a fresh group (the same reset a
    /// clause start performs) and its own quantifier mixing is checked
    /// before the state is discarded -- a full-statement body's clauses
    /// check themselves per clause (redundantly consistent here), while
    /// the bare-pattern form has no clause end and would otherwise lose
    /// the rejection. Restores the enclosing group on both the success
    /// and the error path.
    pub(super) fn with_subquery_body_isolated<T>(
        &mut self,
        body: impl FnOnce(&mut Self) -> ParseResult<T>,
    ) -> ParseResult<T> {
        let (result, body_state) = self.clause_local_isolated(body);
        result.and_then(|out| {
            body_state
                .quantifier_mixing()
                .map_or(Ok(out), |message| Err(self.error(message)))
        })
    }

    /// The pattern-comprehension twin: the inner pattern runs isolated
    /// the same way, and its quantifier forms fold back through
    /// [`ClauseLocalState::fold_pattern_context`] -- a comprehension's
    /// forms never combine with the clause's own, but two
    /// comprehensions of one clause (or a comprehension nested inside
    /// another's map expression) still combine through the shared
    /// `comprehension_quantifiers` accumulator, whose per-clause check
    /// covers the body's own mixing.
    pub(super) fn with_pattern_comprehension_body<T>(
        &mut self,
        body: impl FnOnce(&mut Self) -> ParseResult<T>,
    ) -> ParseResult<T> {
        let (result, body_state) = self.clause_local_isolated(body);
        result.inspect(|_| {
            self.side_effects
                .clause_local
                .fold_pattern_context(&body_state);
        })
    }

    /// The one core both isolation entries share: swap the clause-local
    /// group for a fresh one, run the body, capture the body's own
    /// end-state, restore the enclosing group — on both the success and
    /// the error path — and hand back the body's result with its state.
    fn clause_local_isolated<T>(
        &mut self,
        body: impl FnOnce(&mut Self) -> ParseResult<T>,
    ) -> (ParseResult<T>, ClauseLocalState) {
        let saved = self.side_effects.clause_local;
        self.side_effects.clause_local = ClauseLocalState::default();
        let result = body(self);
        let body_state = self.side_effects.clause_local;
        self.side_effects.clause_local = saved;
        (result, body_state)
    }
}
