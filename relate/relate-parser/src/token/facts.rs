//! The token-fact vocabulary (`token::facts`, REL8-1423): one token
//! type's bracket-relevant fact — whether it can end an expression,
//! requires an operand after it (and, of those, whether it is an
//! infix-only operator that cannot start an expression), or carries
//! neither fact — classified in
//! one exhaustive match over `TokenType` so a variant added there fails
//! to compile here, never silently falling through to "nothing" (the
//! permanent cache-miss class the bracket classification exists to
//! close). The vocabulary is generic `TokenType` kinding, not
//! bracket-specific, so it lives under the token module with the other
//! kind predicates; the bracket classification
//! (`bracket_role::bracket_opens_list_group`, whose module doc carries the
//! history) consumes the first two methods, the parser's `ALL`
//! projection-modifier lookahead consumes `is_infix_only_operator`
//! (ADR-0792), and the `NOT`/`DISTINCT` variable lookaheads consume
//! `cannot_start_operand` (ADR-1005).

use crate::token::TokenType;

/// One token type's bracket fact — exactly one per variant (the module
/// header carries the compile-failure rationale). The third position,
/// heading a relationship pattern (`-`, `<-`), is
/// [`TokenType::is_relationship_start`]'s, the token layer's canonical
/// predicate consulted directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenFact {
    /// The token ends an expression.
    EndsExpression,
    /// The token requires an operand after it.
    IntroducesOperand,
    /// The token requires an operand after it and only ever sits between
    /// two operands (a subset of [`TokenFact::IntroducesOperand`]).
    InfixOnlyOperator,
    /// The token neither ends an expression nor requires an operand.
    Neither,
}

/// The [`TokenFact`] of one token type — the exhaustive classification,
/// every variant in exactly one arm.
fn token_facts(ty: TokenType) -> TokenFact {
    match ty {
        // Ends an expression: value operands, closers, the keyword
        // literal atoms, a `CASE`'s `END`.
        TokenType::Identifier
        | TokenType::String
        | TokenType::InterpString
        | TokenType::Integer
        | TokenType::Float
        | TokenType::ObfuscatedLiteral
        | TokenType::Parameter
        | TokenType::RightParen
        | TokenType::RightBracket
        | TokenType::RightBrace
        | TokenType::TRUE
        | TokenType::FALSE
        | TokenType::NULL
        | TokenType::INFINITY
        | TokenType::NAN
        | TokenType::END => TokenFact::EndsExpression,
        // Introduces an operand: property access, the grouping openers
        // and separators, the arithmetic/string/pipe operators, the six
        // chainable simple comparisons, the operand-requiring keywords
        // (the advanced comparison operators among them). The exception
        // here: `-` is a binary subtraction (its pattern-head half is
        // [`TokenType::is_relationship_start`]'s, consulted directly by
        // the classification).
        TokenType::Dot
        | TokenType::LeftParen
        | TokenType::LeftBracket
        | TokenType::LeftBrace
        | TokenType::Comma
        | TokenType::Colon
        | TokenType::FatArrow
        | TokenType::Dash
        // The comparison family (equality included — assignment's `=` is
        // one of them): the six chainable simple variants of the one
        // set-and-spelling table, [`TokenType::comparison_spelling`];
        // the pin iterates that table, so the set cannot drift from the
        // spellings.
        | TokenType::Plus
        | TokenType::Star
        | TokenType::Pipe
        | TokenType::NOT
        // `=~` is an advanced comparison operator like the
        // `IN`/`STARTS`/`ENDS`/`CONTAINS` spellings above it, not one of
        // the six chainable simple comparisons — its spelling lives in
        // the parser's operator table with theirs.
        | TokenType::CASE
        | TokenType::WHEN
        | TokenType::THEN
        | TokenType::ELSE
        | TokenType::RETURN
        | TokenType::WHERE
        | TokenType::WITH
        | TokenType::UNWIND
        | TokenType::AS
        | TokenType::BY
        | TokenType::ON
        | TokenType::SKIP
        | TokenType::LIMIT
        | TokenType::DISTINCT
        | TokenType::YIELD => TokenFact::IntroducesOperand,
        // Infix-only: an operator that sits only between two operands and
        // cannot start an expression -- it requires an operand after it
        // (so [`TokenType::introduces_operand`] holds) and a keyword-spelled
        // name directly before it is a variable ([`TokenType::is_infix_only_operator`],
        // ADR-0792). `+`, `-` and `[` stay above: each also starts an operand.
        // The six chainable simple comparisons are the set-and-spelling table
        // [`TokenType::comparison_spelling`]; the pin iterates that table.
        TokenType::Equals
        | TokenType::NotEquals
        | TokenType::LessThan
        | TokenType::GreaterThan
        | TokenType::LessEqual
        | TokenType::GreaterEqual
        | TokenType::Slash
        | TokenType::Percent
        | TokenType::Caret
        | TokenType::DoublePipe
        | TokenType::AND
        | TokenType::OR
        | TokenType::XOR
        | TokenType::IN
        | TokenType::IS
        | TokenType::STARTS
        | TokenType::ENDS
        | TokenType::CONTAINS
        | TokenType::RegexMatch => TokenFact::InfixOnlyOperator,
        // Neither: the pattern heads' `<-` (their canonical predicate is
        // [`TokenType::is_relationship_start`]), the stream terminators,
        // the annotations and pattern punctuation, and the clause
        // keywords that start patterns or clauses. Enumerated, not `_`,
        // so a variant added to `TokenType` lands here by name and a
        // maintainer decides.
        TokenType::EOF
        | TokenType::Error
        | TokenType::At
        | TokenType::DoubleColon
        | TokenType::Semicolon
        | TokenType::ArrowRight
        | TokenType::DotDot
        | TokenType::Bang
        | TokenType::Ampersand
        | TokenType::MATCH
        | TokenType::OPTIONAL
        | TokenType::CREATE
        | TokenType::INSERT
        | TokenType::MERGE
        | TokenType::DELETE
        | TokenType::DETACH
        | TokenType::SET
        | TokenType::REMOVE
        | TokenType::ORDER
        | TokenType::ASC
        | TokenType::DESC
        | TokenType::FOREACH
        | TokenType::CALL
        | TokenType::UNION
        | TokenType::ALL
        | TokenType::INDEX
        | TokenType::CONSTRAINT
        | TokenType::FOR
        | TokenType::REQUIRE
        | TokenType::UNIQUE
        | TokenType::EXISTS
        | TokenType::IF
        | TokenType::DROP
        | TokenType::VECTOR
        | TokenType::POINT
        | TokenType::OPTIONS
        | TokenType::NODE
        | TokenType::REL
        | TokenType::COUNT
        | TokenType::COLLECT
        | TokenType::LOAD
        | TokenType::FROM
        | TokenType::CSV
        | TokenType::REDUCE
        | TokenType::SPATIAL
        // `<-`, the other pattern head, carries no fact (the canonical
        // predicate owns the pair) — and so do the relationship
        // pattern's Unicode spellings: unlike `-` they have no operator
        // half, their classification admitting them only where a
        // pattern head or tail can appear.
        | TokenType::ArrowLeft
        | TokenType::UnicodeDash
        | TokenType::UnicodeLeftArrowHead
        | TokenType::UnicodeRightArrowHead
        | TokenType::EXPLAIN
        | TokenType::PROFILE => TokenFact::Neither,
    }
}

impl TokenType {
    /// Whether a token of this type can **end an expression** — the
    /// production read of [`token_facts`], the one classification.
    pub(crate) fn ends_expression(self) -> bool {
        token_facts(self) == TokenFact::EndsExpression
    }

    /// Whether a token of this type **requires an operand after it** —
    /// the production read of [`token_facts`], the one classification.
    pub(crate) fn introduces_operand(self) -> bool {
        matches!(
            token_facts(self),
            TokenFact::IntroducesOperand | TokenFact::InfixOnlyOperator
        )
    }

    /// Whether a token of this type is an operator that only ever sits
    /// **between** two operands -- one that cannot start an expression, so
    /// a keyword-spelled name directly before it is a variable (ADR-0792:
    /// `RETURN all < 2`). `+`, `-` and `[` are not here: each also starts
    /// an operand (`RETURN ALL -1`).
    pub(crate) fn is_infix_only_operator(self) -> bool {
        token_facts(self) == TokenFact::InfixOnlyOperator
    }

    /// Whether a token of this type **cannot start an operand expression**
    /// (ADR-1005). When this token immediately follows `NOT` in expression
    /// position, `NOT` is an ordinary variable reference rather than prefix
    /// unary negation. Similarly used by the projection modifier lookahead
    /// directly after `RETURN`/`WITH`.
    ///
    /// An exhaustive match over [`TokenType`] with no wildcard arm so any
    /// newly added token variant is explicitly classified.
    pub(crate) fn cannot_start_operand(self) -> bool {
        if self.is_infix_only_operator() {
            return true;
        }
        match self {
            // The infix-only operators are covered above.
            TokenType::Equals
            | TokenType::NotEquals
            | TokenType::LessThan
            | TokenType::GreaterThan
            | TokenType::LessEqual
            | TokenType::GreaterEqual
            | TokenType::Slash
            | TokenType::Percent
            | TokenType::Caret
            | TokenType::DoublePipe
            | TokenType::AND
            | TokenType::OR
            | TokenType::XOR
            | TokenType::IN
            | TokenType::IS
            | TokenType::STARTS
            | TokenType::ENDS
            | TokenType::CONTAINS
            | TokenType::RegexMatch => true,

            // Expression delimiters, closers, separators, punctuation,
            // ordering and CASE keywords that cannot start an operand.
            TokenType::RightParen
            | TokenType::RightBracket
            | TokenType::RightBrace
            | TokenType::Comma
            | TokenType::Dot
            | TokenType::Colon
            | TokenType::DoubleColon
            | TokenType::Pipe
            | TokenType::Star
            | TokenType::Semicolon
            | TokenType::EOF
            | TokenType::Error
            | TokenType::At
            | TokenType::FatArrow
            | TokenType::DotDot
            | TokenType::Bang
            | TokenType::Ampersand
            | TokenType::ArrowLeft
            | TokenType::ArrowRight
            | TokenType::UnicodeDash
            | TokenType::UnicodeLeftArrowHead
            | TokenType::UnicodeRightArrowHead
            | TokenType::ASC
            | TokenType::DESC
            | TokenType::WHEN
            | TokenType::THEN
            | TokenType::ELSE
            | TokenType::END => true,

            // Tokens that CAN start an operand expression:
            // 1. Value literals and identifiers/parameters
            TokenType::Identifier
            | TokenType::Integer
            | TokenType::Float
            | TokenType::String
            | TokenType::InterpString
            | TokenType::ObfuscatedLiteral
            | TokenType::Parameter
            | TokenType::TRUE
            | TokenType::FALSE
            | TokenType::NULL
            | TokenType::INFINITY
            | TokenType::NAN
            // 2. Expression openers and unary operators
            | TokenType::LeftParen
            | TokenType::LeftBracket
            | TokenType::LeftBrace
            | TokenType::Plus
            | TokenType::Dash
            | TokenType::NOT
            // 3. Keywords that start expression forms (CASE, COUNT,
            // EXISTS, COLLECT, ALL, REDUCE, VECTOR) or act as
            // variables/symbolic names
            | TokenType::CASE
            | TokenType::COUNT
            | TokenType::COLLECT
            | TokenType::EXISTS
            | TokenType::ALL
            | TokenType::REDUCE
            | TokenType::VECTOR
            | TokenType::POINT
            | TokenType::OPTIONS
            | TokenType::NODE
            | TokenType::REL
            | TokenType::SPATIAL
            | TokenType::FROM
            | TokenType::INDEX
            | TokenType::CONSTRAINT
            | TokenType::RETURN
            | TokenType::MATCH
            | TokenType::OPTIONAL
            | TokenType::CREATE
            | TokenType::INSERT
            | TokenType::MERGE
            | TokenType::DELETE
            | TokenType::DETACH
            | TokenType::SET
            | TokenType::REMOVE
            | TokenType::WITH
            | TokenType::UNWIND
            | TokenType::WHERE
            | TokenType::ORDER
            | TokenType::BY
            | TokenType::LIMIT
            | TokenType::SKIP
            | TokenType::AS
            | TokenType::DISTINCT
            | TokenType::FOREACH
            | TokenType::CALL
            | TokenType::YIELD
            | TokenType::UNION
            | TokenType::ON
            | TokenType::FOR
            | TokenType::REQUIRE
            | TokenType::UNIQUE
            | TokenType::IF
            | TokenType::DROP
            | TokenType::LOAD
            | TokenType::CSV
            | TokenType::EXPLAIN
            | TokenType::PROFILE => false,
        }
    }
}

#[cfg(test)]
mod tests;
