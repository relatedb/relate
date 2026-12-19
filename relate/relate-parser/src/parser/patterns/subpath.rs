//! The parenthesized subpath group: `((...) [WHERE ...])` (CIP-14) and its
//! quantified form (CIP-28) — the one element-loop arm that can complete
//! the whole path.

use super::*;

impl<'a> Parser<'a> {
    /// Parses a parenthesized subpath group at the position of its outer
    /// `(` and adopts it into the enclosing `path`, mirroring the
    /// fill-in-place shape of the sibling bracket body
    /// (`Parser::parse_rel_bracket_body`): the group body (recursing
    /// through the pattern-body reader), its optional `WHERE`, the
    /// closing `)`, and — when a quantifier follows — the quantifier with
    /// the minimum-length and nesting checks, pushed onto `path` as one
    /// more element. An unquantified group either completes the whole path
    /// (when nothing precedes or follows it) or flattens into `path` when
    /// juxtaposed with another non-relationship element (without a sub-path
    /// variable or sub-path `WHERE`). Returns whether the group completed
    /// the whole path — `true`, the caller returns the path; `false`, the
    /// loop continues.
    ///
    /// `subpath_binding_allowed` is the 42N42 sub-path-binding rule,
    /// resolved once by the enclosing reader (the path is named, or the
    /// search is selective) and threaded unchanged through the group
    /// recursion; see the gate below.
    pub(super) fn parse_parenthesized_subpath(
        &mut self,
        subpath_binding_allowed: bool,
        grammar: BodyGrammar,
        path: &mut PatternPath,
    ) -> ParseResult<bool> {
        let group_start = self.start_offset();
        self.next_token(); // consume outer (
        let body_start = self.start_offset();

        // ADR-0257: nested parenthesized subpaths recurse here directly,
        // bypassing `parse_expression`, so each level must count
        // separately (LABS-69). A group's own body is a pattern position —
        // even inside a comprehension commit, its juxtaposition rules are
        // the general grammar's.
        let inner = self.with_expr_depth(|p| {
            p.parse_pattern_path_body(subpath_binding_allowed, BodyGrammar::Pattern)
        })?;
        let body_span = self.span_from(body_start);
        let where_expr = if self.peek_type() == TokenType::WHERE {
            self.next_token();
            Some(self.parse_expression()?)
        } else {
            None
        };
        self.expect(TokenType::RightParen)?;

        // Fold any nested group's `WHERE` with this group's own `WHERE` once
        // so all three adoption arms (quantified, juxtaposed, whole-path)
        // observe the same combined predicate and never drop an inner filter.
        let name = inner.carried_name().cloned();
        let mut combined_where = inner.where_expr;
        combine_where_expr(&mut combined_where, where_expr);

        if self.peek_type().is_quantifier_start() {
            self.adopt_quantified_group(
                group_start,
                SourceSpan(body_span),
                name,
                inner.elements,
                combined_where,
                path,
            )?;
            return Ok(false);
        }
        let juxtaposed = !path.elements.is_empty() || self.peek_type().starts_pattern_element();
        if juxtaposed {
            self.admit_juxtaposed_group(
                grammar,
                name.is_some(),
                combined_where.is_some(),
                inner.elements,
                path,
            )?;
            return Ok(false);
        }
        self.adopt_whole_path_group(
            subpath_binding_allowed,
            name,
            inner.elements,
            combined_where,
            path,
        )?;
        Ok(true)
    }

    fn adopt_quantified_group(
        &mut self,
        group_start: u32,
        body_span: SourceSpan,
        name: Option<SmallName>,
        elements: Vec<PatternElement>,
        where_expr: Option<Expr>,
        path: &mut PatternPath,
    ) -> ParseResult<()> {
        let quantifier = self.parse_quantifier()?;
        // The operand's minimum path length must be > 0 -- a single
        // node pattern cannot be quantified.
        let has_relationship = elements
            .iter()
            .any(|e| matches!(e, PatternElement::Relationship(_)));
        if !has_relationship {
            return Err(self.error(
                "MinimumPathLengthZero: the operand of a quantified path pattern must have a minimum path length greater than zero",
            ));
        }
        // Quantified path patterns cannot be nested, directly or
        // through concatenation.
        if contains_quantification(&elements) {
            return Err(
                self.error("NestedQuantification: quantified path patterns cannot be nested")
            );
        }
        let quantified = QuantifiedPathPattern {
            subpath_variable: name,
            body_span,
            elements,
            where_expr,
            quantifier,
        };
        path.elements.push(PatternElement::Quantified(
            self.spanned(quantified, group_start),
        ));
        Ok(())
    }

    fn admit_juxtaposed_group(
        &self,
        grammar: BodyGrammar,
        has_name: bool,
        has_where: bool,
        elements: Vec<PatternElement>,
        path: &mut PatternPath,
    ) -> ParseResult<()> {
        // A relationship pattern cannot connect directly to a parenthesized
        // path pattern (only to node patterns).
        if matches!(path.elements.last(), Some(PatternElement::Relationship(_)))
            || self.peek_type().is_pattern_body_relationship_start()
        {
            return Err(self.error(
                "UnquantifiedParenthesizedPattern: an unquantified parenthesized path pattern cannot be connected directly to a relationship pattern",
            ));
        }
        if has_name {
            return Err(self.unsupported_subpath_binding());
        }
        if has_where {
            return Err(self.error(
                "UnquantifiedParenthesizedPattern: an unquantified parenthesized path pattern with a WHERE clause cannot be juxtaposed with other pattern elements",
            ));
        }
        if matches!(elements.first(), Some(PatternElement::Node(_))) {
            if let Some(message) = grammar.juxtaposed_group_node_rejection(path.elements.last()) {
                return Err(self.error(message));
            }
        }
        if let Some(message) = grammar.adopted_relationship_rejection(&elements) {
            return Err(self.error(message));
        }
        path.elements.extend(elements);
        Ok(())
    }

    fn adopt_whole_path_group(
        &self,
        subpath_binding_allowed: bool,
        name: Option<SmallName>,
        elements: Vec<PatternElement>,
        where_expr: Option<Expr>,
        path: &mut PatternPath,
    ) -> ParseResult<()> {
        // Neo4j 2026 (Cypher 25) supports naming a parenthesized group
        // only under a selective path search (ANY / SHORTEST...). Under
        // ALL, or with no selector (the implicit ALL), `(p = ...)` as the
        // whole path body is 42N42 "sub-path assignment is not
        // supported". The unnamed group stays legal in every selector,
        // and so does an outer path name (`p = ((:A)-->+(:B))`). Relate
        // keeps the sub-path form when the enclosing pattern
        // carries its own path name (`p = (q = …)`), an extension the
        // compatibility corpus does not pin. The name is read once,
        // through the same accessor the adoption below uses, so a name
        // adopted from a nested group trips the gate exactly when the
        // group's own written name does.
        if name.is_some() && !subpath_binding_allowed {
            return Err(self.unsupported_subpath_binding());
        }
        path.elements = elements;
        combine_where_expr(&mut path.where_expr, where_expr);
        // The group's own sub-path name stays in `subpath_variable` (not
        // `variable`, which is the enclosing `p = …` name). Keeping the
        // two apart lets the validator tell a group reading its *own*
        // name inside its `WHERE` (Neo4j-legal, `ANY SHORTEST (q = (…)
        // WHERE length(q) …)`) from an enclosing path variable read there
        // (42I21, `p = ((…) WHERE length(p) …)`): both bind the path
        // value, so `path_names()` is unchanged.
        path.subpath_variable = name;
        Ok(())
    }

    fn unsupported_subpath_binding(&self) -> crate::error::ParseError {
        self.error("UnsupportedSubPathBinding: sub-path assignment is not supported")
    }
}

fn combine_where_expr(slot: &mut Option<Expr>, extra: Option<Expr>) {
    let Some(right) = extra else {
        return;
    };
    *slot = match slot.take() {
        Some(left) => Some(Expr::unspanned(ExprKind::Binary(Box::new(BinaryExpr {
            left,
            op: operators::AND,
            right,
        })))),
        None => Some(right),
    };
}
