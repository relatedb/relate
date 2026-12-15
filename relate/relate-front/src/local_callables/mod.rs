//! CIP-231 local callables: the front-end resolver that rewrites `DEFINE`
//! blocks and their call sites away before lowering (ADR-0382).
//!
//! The parser attaches every `DEFINE PROCEDURE`/`DEFINE FUNCTION` block to
//! the [`Statement`] whose block heads it ([`Statement::definitions`]).
//! This module walks the whole statement tree once, in scope order, and
//! eliminates local callables: each definition is validated, its body
//! rewritten (so nested definitions and nested invocations resolve
//! first), and each visible call site rewritten into plain pre-existing
//! Cypher (see [`rewrite`]). The planner and executor never see a local
//! callable.
//!
//! Scoping (the CIP's visibility rules, made structural):
//!
//! - A definition is visible only inside the statement block that contains
//!   it and the blocks nested within it (a fresh frame per block: UNION
//!   arms, NEXT stages, `CALL`/expression-subquery bodies, and WHEN/ELSE
//!   arms are each their own block, so a definition never escapes its
//!   block -- "Local callable not visible because: defined in another
//!   (sub)query").
//! - Within its block, a definition is visible only from its own position
//!   onward (registration order -- "no calls before definition").
//! - A call site inside a callable's own body, or inside the body of a
//!   callable defined within it, cannot name it (the `bodies` stack --
//!   "recursive calls are not supported", "call of parent definition").
//! - Compilation-unit-wide name uniqueness per kind (procedures and
//!   functions are independent namespaces, CIP-230): a repeated name is
//!   the 42I77 error.
//!
//! Gating: the engine's statement admission calls
//! [`crate::parse_and_lower_statement_with_preview`], which fails closed
//! on any `DEFINE` with the ADR-0371 authored error unless
//! `RELATE_PREVIEW` enables `local-callables` (the same admission path
//! as the CIP-278 `hybrid-search` gate).

mod inline;
mod rewrite;
mod validate;
mod visit;

/// The parsed body's emitted yield-column names, as the resolver's YIELD
/// mapping reads them — the one derivation, re-exported for the
/// compat-callables table's health test (ADR-0699), which pins each
/// table row's `returns` to what its body actually emits.
#[cfg(test)]
pub(crate) use validate::body_export_names;

use crate::ident_hash::IdentHashSet;
use relate_names::SmallName;

use relate_core::{Error, Result};
#[cfg(test)]
use relate_error::EngineError;

#[cfg(test)]
use crate::ast::tree::walk_statement_tree;
use crate::validate::CallSite;
use relate_parser::{
    Expr, ExprKind, LocalCallableKind, LocalDefinition, LocalDefinitionBody, LocalParam, Statement,
};

/// Rewrites every local callable definition and call site in `stmt` away.
/// Called by the front-end parse entries before lowering; after it, no
/// `DEFINE` block and no local invocation remains anywhere in the tree.
/// All the CIP-231 authored errors (name conflicts, recursion, USE and
/// `IN TRANSACTIONS` combinations, non-scalar function bodies, procedure
/// output-signature mismatches) are raised here, before lowering.
pub(crate) fn resolve(stmt: &mut Statement) -> Result<()> {
    let mut resolver = Resolver::default();
    resolver.resolve_statement(stmt, CallSite::of_statement(stmt))?;
    if resolver.has_definitions && resolver.has_in_transactions {
        return Err(Error::syntax(
            "'CALL { ... } IN TRANSACTIONS' is not supported in combination with 'DEFINE'.",
        ));
    }
    Ok(())
}

/// Whether the statement's AST carries a CIP-231 `DEFINE` block anywhere
/// (a local callable definition at any subquery depth) -- the predicate
/// the ADR-0371 `local-callables` preview gate checks before the resolver
/// rewrites anything. A walk error propagates: the gate never answers
/// "no" over a tree it could not walk.
#[cfg(test)]
pub fn statement_uses_local_callables(stmt: &Statement) -> std::result::Result<bool, EngineError> {
    let mut uses = false;
    walk_statement_tree(
        stmt,
        &mut |stmt| {
            if !stmt.definitions().is_empty() {
                uses = true;
            }
            Ok(())
        },
        &mut |_| Ok(()),
        &mut |_| Ok(()),
    )?;
    Ok(uses)
}

/// One registered local callable: everything a call-site rewrite needs,
/// cloned out of its frame at lookup (a callable may be called many times,
/// and each rewrite consumes its own copy of the body).
///
/// Local callables are deliberately keyed by verbatim authored spelling
/// (`SmallName`), for both procedures and functions — distinct from
/// built-in functions' case-insensitive `FunctionName` identity — so
/// `frame_callable` and `lookup` compare raw authored text (`&str`).
#[derive(Clone)]
struct Callable {
    kind: LocalCallableKind,
    name: SmallName,
    params: Vec<LocalParam>,
    body: LocalDefinitionBody,
}

/// The resolver state: the scope frames (one per statement block, the
/// innermost last), the body stack (recursion guard), the
/// compilation-unit-wide name registries, and the whole-unit flags.
#[derive(Default)]
pub(super) struct Resolver {
    frames: Vec<Vec<Callable>>,
    bodies: Vec<(LocalCallableKind, SmallName)>,
    /// The compilation-unit-wide name registry, keyed on the (kind,
    /// name) pair -- procedures and functions are independent namespaces
    /// (CIP-230), so the pair is one vocabulary, not two parallel sets.
    names: IdentHashSet<(LocalCallableKind, SmallName)>,
    has_definitions: bool,
    has_in_transactions: bool,
    /// The fresh-internal-name counter of this resolve pass (see
    /// `rewrite.rs`'s `next_internal_name`).
    internal_counter: usize,
    /// The call-site expansion budget (security): each rewritten call
    /// site deep-clones its definition's body, so chained definitions
    /// compound exponentially. One budget for the whole compilation
    /// unit bounds the total expansion before the clone storm can
    /// hang or OOM the process (a preview-gated store still serves
    /// untrusted queries).
    expansions: u32,
}

impl Resolver {
    /// Resolves one statement block at call site `site`: registers its
    /// definitions (rewriting each body first, in order), rewrites its
    /// clauses, then recurses into its UNION arms and NEXT stages, each a
    /// fresh frame. This block's clauses and UNION arms sit at
    /// `site.of_stage(stmt)`; the NEXT-stage recursion takes `site`
    /// because the callee derives its own stage site, so a stage feeding a
    /// NEXT can never inherit a body site's leniency. The stage rule
    /// matters here, on the written statement, so a local call gets the
    /// registered verdict at every position: once the rewrite replaces the
    /// call with a subquery ending in a `RETURN`, the downstream
    /// call-site validator can no longer see the shape to reject it.
    pub(super) fn resolve_statement(&mut self, stmt: &mut Statement, site: CallSite) -> Result<()> {
        self.frames.push(Vec::new());
        // The head phase runs inside the frame; every exit path below
        // pops it — an error mid-head leaves no stale frame behind (the
        // whole resolve aborts on one, but the invariant holds by
        // construction, not by the abort masking it).
        let head = self.resolve_framed_block(stmt, site);
        // The frame's extent is the parser-provenance flag, one branch:
        // a brace-wrapped statement's definitions do not escape its
        // braces — the UNION arms and NEXT stages chained *after* a
        // `{ DEFINE … }` body are sibling blocks, not nested ones, so
        // the frame dies with the braces — while an unbraced block's
        // definitions, per the grammar, head its whole `<statement
        // block>`, so they DO reach its stages and the frame dies after
        // the chain.
        if stmt.brace_wrapped {
            self.frames.pop();
            let head_site = head?;
            self.resolve_chain(stmt, site, head_site)
        } else {
            let result = head.and_then(|head_site| self.resolve_chain(stmt, site, head_site));
            self.frames.pop();
            result
        }
    }

    /// The block's head phase, inside the pushed frame: register the
    /// definitions (rewriting each body first, in order), rewrite the
    /// statement-level VALUE definitions' expressions, then the clauses
    /// at the head stage site — the site value the chain phase reads.
    fn resolve_framed_block(&mut self, stmt: &mut Statement, site: CallSite) -> Result<CallSite> {
        let definitions = std::mem::take(&mut stmt.definitions);
        for definition in definitions {
            self.register_definition(definition)?;
        }
        for value_clause in stmt.all_value_defs_mut() {
            for binding in &mut value_clause.bindings {
                self.visit_expr(&mut binding.expr)?;
            }
        }
        let head_site = site.of_stage(stmt);
        self.visit_clauses(&mut stmt.clauses, head_site)?;
        Ok(head_site)
    }

    /// The block's chain, below its head clauses: each UNION arm at the
    /// head's stage site, each NEXT stage as its own block at the
    /// block's site (the callee derives its own stage site).
    fn resolve_chain(
        &mut self,
        stmt: &mut Statement,
        site: CallSite,
        head_site: CallSite,
    ) -> Result<()> {
        if let Some(union) = &mut stmt.union {
            self.resolve_statement(&mut union.statement, head_site)?;
        }
        if let Some(next) = &mut stmt.next {
            self.resolve_statement(next, site)?;
        }
        Ok(())
    }

    /// Validates one definition, rewrites its body (with the recursion
    /// guard raised), and registers it in the current frame.
    fn register_definition(&mut self, definition: LocalDefinition) -> Result<()> {
        self.has_definitions = true;
        validate::validate_definition(&definition)?;
        if !self
            .names
            .insert((definition.kind, definition.name.clone()))
        {
            return Err(Error::syntax(format!(
                "Local callable {}() is already defined.",
                definition.name
            )));
        }
        let mut body = inline::as_expression_body(definition.kind, definition.body);
        self.bodies.push((definition.kind, definition.name.clone()));
        let result = match &mut body {
            LocalDefinitionBody::Expression(expr) => self.visit_expr(expr),
            LocalDefinitionBody::Query(query) => self.resolve_statement(query, CallSite::Body),
        };
        self.bodies.pop();
        result?;
        self.frames
            .last_mut()
            .expect("resolve_statement pushed a frame")
            .push(Callable {
                kind: definition.kind,
                name: definition.name,
                params: definition.params,
                body,
            });
        Ok(())
    }

    /// The visible local callable of `kind` named `name`, innermost frame
    /// first: the one frame search the call-site validation's predicate and
    /// [`Resolver::lookup`] both read. Matches verbatim authored spelling
    /// (`&str`) — local callables are spelling-keyed for both kinds.
    fn frame_callable(&self, kind: LocalCallableKind, name: &str) -> Option<&Callable> {
        self.frames.iter().rev().find_map(|frame| {
            frame
                .iter()
                .find(|callable| callable.kind == kind && callable.name == *name)
        })
    }

    /// The visible callable of `kind` named `name` (verbatim authored
    /// spelling), innermost frame first, or `None` when the name is not a
    /// visible local callable (the call site then falls through to the
    /// engine's own named-callable handling). A name on the body stack is the
    /// recursion error.
    fn lookup(&mut self, kind: LocalCallableKind, name: &str) -> Result<Option<Callable>> {
        if self
            .bodies
            .iter()
            .any(|(body_kind, body_name)| *body_kind == kind && *body_name == *name)
        {
            return Err(Error::syntax(format!(
                "Local callable {name}() is not visible from this call site: recursive \
                 calls and calls of parent definitions are not supported"
            )));
        }
        if let Some(callable) = self.frame_callable(kind, name).cloned() {
            // The budget is charged at the clone's birth (the only
            // place every lookup consumer -- the rewrites, any future
            // call-site kind -- pays by construction, not by remembered
            // convention).
            self.charge_expansion(&callable.body)?;
            return Ok(Some(callable));
        }
        Ok(None)
    }

    /// The function-invocation rewrite arm of [`Self::visit_expr`] (the
    /// visitor itself lives in `rewrite.rs`): looks the name up and
    /// replaces the call expression -- by the body itself when an
    /// expression body is [`inline::inlinable`] (REL8-2977), otherwise by
    /// the scalar-subquery rewrite. The arguments are already visited by
    /// the caller.
    pub(super) fn rewrite_function_call(&mut self, expr: &mut Expr) -> Result<()> {
        let call_span = expr.span;
        let ExprKind::FunctionCall(call) = &mut expr.kind else {
            return Ok(());
        };
        let Some(callable) = call
            .name
            .with_str(|text| self.lookup(LocalCallableKind::Function, text))?
        else {
            return Ok(());
        };
        let mut args = std::mem::take(&mut call.args);
        let distinct = call.distinct;
        // The call-shape rule this arm owns: DISTINCT is an aggregate
        // modifier and a local function is never one -- rejected here, at
        // the shape's owner, before either expansion arm runs.
        if distinct {
            return Err(relate_core::Error::syntax(format!(
                "invalid use of DISTINCT with non-aggregate function. DISTINCT cannot be used \
                 with the {}() function",
                callable.name
            )));
        }
        if let LocalDefinitionBody::Expression(body) = &callable.body {
            if inline::inlinable(body, &callable.params) {
                args = rewrite::complete_args(&callable.name, &callable.params, args)?;
                if let Some(expanded) = self.inline_function_body(&callable.params, body, &args)? {
                    // The inlined body stands where the call was written.
                    *expr = Expr::new(expanded.kind, call_span);
                    return Ok(());
                }
            }
        }
        *call = self.rewrite_function_invocation(
            &callable.name,
            &callable.params,
            &callable.body,
            args,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_and_lower;

    #[test]
    fn statement_uses_local_callables_cleanly() {
        let stmt = relate_parser::parse("MATCH (n) RETURN n").unwrap();
        assert!(!statement_uses_local_callables(&stmt).unwrap());
    }

    fn err(query: &str) -> String {
        parse_and_lower(query).unwrap_err().to_string()
    }

    #[test]
    fn simple_function_invocation_rewrites_and_lowers() {
        parse_and_lower(
            "DEFINE FUNCTION isEven(num) = CASE WHEN num % 2 = 0 THEN true ELSE false END \
             UNWIND range(1,4) AS x RETURN x, isEven(x) AS isEven",
        )
        .unwrap();
    }

    #[test]
    fn namespaced_procedure_call_rewrites_and_lowers() {
        parse_and_lower(
            "DEFINE PROCEDURE foo.bar() { RETURN 123 AS abc } \
             CALL foo.bar() YIELD abc RETURN abc",
        )
        .unwrap();
    }

    #[test]
    fn duplicate_names_across_the_unit_are_rejected() {
        let error = err("DEFINE PROCEDURE foo() { RETURN 1 AS a } \
             DEFINE PROCEDURE foo() { RETURN 2 AS a } \
             CALL foo() YIELD a RETURN a");
        assert!(
            error.contains("Local callable foo() is already defined."),
            "{error}"
        );
    }

    #[test]
    fn recursion_and_parent_calls_are_rejected() {
        let error = err("DEFINE FUNCTION foo() { RETURN foo() AS x LIMIT 1 } RETURN foo()");
        assert!(
            error.contains("recursive calls and calls of parent definitions"),
            "{error}"
        );
        let error = err(
            "DEFINE PROCEDURE foo() { DEFINE PROCEDURE bar() { CALL foo() YIELD a \
             RETURN a AS b } RETURN 1 AS a } CALL foo() YIELD a RETURN a",
        );
        assert!(
            error.contains("recursive calls and calls of parent definitions"),
            "{error}"
        );
    }

    #[test]
    fn definitions_do_not_escape_their_block() {
        // A definition inside a braced body is invisible after the braces:
        // the NEXT stage's call falls through to the engine's own
        // named-procedure path (the unknown-procedure error fires at
        // execution, pinned by the integration tests) instead of the
        // local rewrite -- the first stage, inside the braces, rewrites.
        parse_and_lower(
            "{ DEFINE PROCEDURE foo() { RETURN 1 AS a } CALL foo() YIELD a RETURN a } \
             NEXT CALL foo() YIELD a RETURN a",
        )
        .unwrap();
    }

    #[test]
    fn use_inside_bodies_is_rejected() {
        let error =
            err("DEFINE PROCEDURE foo() { USE neo4j RETURN 1 AS a } CALL foo() YIELD a RETURN a");
        assert!(
            error.contains("USE clause is not supported in local procedure definitions."),
            "{error}"
        );
        let error =
            err("DEFINE FUNCTION f() { USE neo4j MATCH (n) RETURN n.name LIMIT 1 } RETURN f()");
        assert!(
            error.contains("USE clause is not supported in local function definitions."),
            "{error}"
        );
    }

    #[test]
    fn in_transactions_combination_is_rejected() {
        let error =
            err("DEFINE FUNCTION f() = 1 CALL { RETURN 1 AS a } IN TRANSACTIONS RETURN f()");
        assert!(
            error.contains(
                "'CALL { ... } IN TRANSACTIONS' is not supported in combination with 'DEFINE'."
            ),
            "{error}"
        );
    }

    #[test]
    fn non_scalar_function_bodies_are_rejected() {
        let error = err("DEFINE FUNCTION f() { RETURN 1 AS a, 2 AS b } RETURN f()");
        assert!(
            error.contains("More than one projection item in the query function definition body"),
            "{error}"
        );
        let error = err("DEFINE FUNCTION f() { MATCH (n) RETURN n.name } RETURN f()");
        assert!(
            error.contains("No LIMIT 1 or total aggregation in the query function definition body"),
            "{error}"
        );
        // A body with no RETURN at all names its own shape.
        let error = err("DEFINE FUNCTION f() { MATCH (n:Person) } RETURN f()");
        assert!(
            error.contains("No RETURN clause in the query function definition body"),
            "{error}"
        );
        // `RETURN *` is its own rejection shape, not the multi-item one.
        let error = err("DEFINE FUNCTION f() { MATCH (n:Person) RETURN * } RETURN f()");
        assert!(
            error.contains("A star projection in the query function definition body"),
            "{error}"
        );
        // LIMIT 1 and aggregation bodies are the two scalar shapes.
        parse_and_lower(
            "DEFINE FUNCTION f() { MATCH (n:Person) RETURN n.name LIMIT 1 } RETURN f()",
        )
        .unwrap();
        parse_and_lower("DEFINE FUNCTION f() { MATCH (n:Person) RETURN count(n) } RETURN f()")
            .unwrap();
        // `count(*)` is the CountStar node, not a function call -- the
        // canonical aggregate predicate accepts it without a LIMIT.
        parse_and_lower("DEFINE FUNCTION f() { MATCH (n:Person) RETURN count(*) } RETURN f()")
            .unwrap();
    }

    #[test]
    fn union_function_bodies_are_rejected() {
        // A UNION body never guarantees a single row, per-arm scalar shapes
        // notwithstanding.
        let error = err(
            "DEFINE FUNCTION f() { RETURN 1 AS a LIMIT 1 UNION RETURN 2 AS a LIMIT 1 } \
             RETURN f()",
        );
        assert!(
            error.contains("UNION over LIMIT 1s does not guarantee a single row result"),
            "{error}"
        );
        let error = err(
            "DEFINE FUNCTION f() { MATCH (n) RETURN count(n) AS a UNION ALL MATCH (n) \
             RETURN sum(n.x) AS a } RETURN f()",
        );
        assert!(
            error.contains("UNION over total aggregations does not guarantee a single row result"),
            "{error}"
        );
        // A non-scalar arm or a mix of scalar shapes takes the generic
        // reason.
        let error = err(
            "DEFINE FUNCTION f() { MATCH (n) RETURN n.name, n.age UNION MATCH (n) \
             RETURN n.name, n.age } RETURN f()",
        );
        assert!(
            error.contains("UNION does not guarantee a single row result"),
            "{error}"
        );
        let error = err(
            "DEFINE FUNCTION f() { MATCH (n) RETURN n.name LIMIT 1 UNION MATCH (n) \
             RETURN count(n) AS a } RETURN f()",
        );
        assert!(
            error.contains("UNION does not guarantee a single row result"),
            "{error}"
        );
        // The restriction is the function body's scalar shape: procedure
        // bodies keep UNION.
        parse_and_lower(
            "DEFINE PROCEDURE p() { RETURN 1 AS a UNION RETURN 2 AS a } CALL p() YIELD a RETURN a",
        )
        .unwrap();
    }

    #[test]
    fn procedure_output_signature_mismatches_are_rejected() {
        let error = err(
            "DEFINE PROCEDURE foo(x) :: (foo :: STRING, bar) { RETURN \"foo\" AS foo } \
             CALL foo(1) YIELD foo RETURN foo",
        );
        assert!(
            error.contains("Return column bar is missing to match output signature"),
            "{error}"
        );
        let error = err(
            "DEFINE PROCEDURE foo(x) :: (bar :: INT) { RETURN 123 AS baz } \
             CALL foo(1) YIELD baz RETURN baz",
        );
        assert!(
            error.contains("output signature of local procedure foo"),
            "{error}"
        );
    }

    #[test]
    fn unaliased_procedure_returns_are_rejected() {
        let error = err("DEFINE PROCEDURE foo() { RETURN 123 } CALL foo() YIELD `123` RETURN 1");
        assert!(error.contains("must be aliased (use AS)"), "{error}");
    }

    #[test]
    fn missing_yield_is_rejected_for_non_empty_bodies() {
        let error = err("DEFINE PROCEDURE foo() { RETURN 1 AS a } CALL foo() RETURN 1 AS one");
        assert!(
            error.contains(
                "Procedure call inside a query does not support naming results implicitly."
            ),
            "{error}"
        );
        // A FINISH (void) body needs no YIELD.
        parse_and_lower(
            "DEFINE PROCEDURE foo() { CREATE (n:Void {id: 1}) FINISH } \
             CALL foo() RETURN 1 AS one",
        )
        .unwrap();
    }

    /// The two terminal-name facts stay split at the call site: a FINISH
    /// (void) body called with `YIELD *` reports its own missing-RETURN
    /// rejection, not the unnameable-item message it used to share with
    /// that fact.
    #[test]
    fn yield_star_on_a_finish_body_names_its_own_rejection() {
        let error = err("DEFINE PROCEDURE foo() { CREATE (n:Void {id: 1}) FINISH } \
             CALL foo() YIELD *");
        assert!(
            error.contains("a procedure body with no terminal RETURN cannot be yielded with `*`"),
            "{error}"
        );
    }

    #[test]
    fn yielding_unknown_columns_is_rejected() {
        let error =
            err("DEFINE PROCEDURE foo() { RETURN 1 AS a } CALL foo() YIELD c AS y RETURN y");
        assert!(
            error.contains("The procedure return column c is not defined for this procedure."),
            "{error}"
        );
    }

    #[test]
    fn distinct_on_local_functions_is_rejected() {
        let error = err("DEFINE FUNCTION f(x) = x RETURN f(DISTINCT x)");
        assert!(
            error.contains("DISTINCT cannot be used with the f() function"),
            "{error}"
        );
    }

    #[test]
    fn variable_referencing_defaults_are_rejected() {
        let error = err("DEFINE FUNCTION f(x = y) = x RETURN f(1)");
        assert!(
            error.contains(
                "default values of local callable parameters may not reference variables"
            ),
            "{error}"
        );
    }

    #[test]
    fn arity_mismatches_are_rejected() {
        let error = err("DEFINE FUNCTION f(a, b, c = 1) = a RETURN f(1, 2, 3, 4)");
        assert!(
            error.contains("expects at most 3 argument(s), got 4"),
            "{error}"
        );
        let error = err("DEFINE PROCEDURE p(a, b) { RETURN a AS r } CALL p(1) YIELD r RETURN r");
        assert!(
            error.contains("expects at least 2 argument(s), got 1"),
            "{error}"
        );
    }

    #[test]
    fn function_invoking_function_resolves() {
        parse_and_lower(
            "DEFINE FUNCTION numberOfDigits(num) = CASE WHEN num = 0 THEN 1 \
             ELSE toInteger(ceil(log10(abs(num)+1))) END \
             DEFINE FUNCTION isEven(num) = CASE WHEN num % 2 = 0 THEN true ELSE false END \
             DEFINE FUNCTION hasEvenNumberOfDigits(num) = isEven(numberOfDigits(num)) \
             UNWIND [-11, -1, 0, 17, 100] AS x RETURN x, hasEvenNumberOfDigits(x)",
        )
        .unwrap();
    }

    #[test]
    fn a_local_function_shadows_the_built_in_name() {
        // SHADOW-BUILT-IN-CALLABLE-PER-COMPILATION-UNIT: the local one
        // wins inside the unit.
        parse_and_lower("DEFINE FUNCTION abs(x) = x * -1 UNWIND [1, 2] AS n RETURN abs(n) AS a")
            .unwrap();
    }

    /// The declared parameter type's compile-time half (ADR-0917): an
    /// argument whose statically-known kind contradicts the written type
    /// is refused at the call site — the literal rule subsumed into the
    /// kind rule, so the pinned literal sentence stays and the computed
    /// expressions the literal rule never judged join it.
    #[test]
    fn statically_decided_argument_kinds_are_refused_at_call_sites() {
        for (query, sentence) in [
            // The pinned literal sentence, unchanged.
            (
                "DEFINE FUNCTION f(x :: INTEGER) = x RETURN f(true)",
                "Type mismatch: expected to be INTEGER but was BOOLEAN",
            ),
            // A declared-return call: `toString` is a String whatever its
            // argument spells.
            (
                "DEFINE FUNCTION f(x :: INTEGER) = x RETURN f(toString(1))",
                "Type mismatch: expected to be INTEGER but was STRING",
            ),
            // The temporal family's declared domain, wire-named.
            (
                "DEFINE FUNCTION f(x :: INTEGER) = x RETURN f(date())",
                "Type mismatch: expected to be INTEGER but was DATE",
            ),
            // A constant expression over literals keeps its decided kind.
            (
                "DEFINE PROCEDURE p(in :: STRING) :: (r) { RETURN in AS r } \
                  CALL p(1 + 1) YIELD r RETURN r",
                "Type mismatch: expected to be STRING but was INTEGER",
            ),
            // A list's decided element kind refutes the declared element.
            (
                "DEFINE PROCEDURE p(in :: LIST<INTEGER>) :: (r) { RETURN in AS r } \
                  CALL p(['a']) YIELD r RETURN r",
                "Type mismatch: expected to be LIST<INTEGER> but was LIST<STRING>",
            ),
            // A map literal refutes every scalar declared type.
            (
                "DEFINE PROCEDURE p(in :: INTEGER) :: (r) { RETURN in AS r } \
                  CALL p({a: 1}) YIELD r RETURN r",
                "Type mismatch: expected to be INTEGER but was MAP",
            ),
            // A union names itself when every member refuses.
            (
                "DEFINE FUNCTION f(x :: INTEGER | FLOAT) = x RETURN f('a')",
                "Type mismatch: expected to be INTEGER | FLOAT but was STRING",
            ),
            // A defaulted parameter's computed default is judged like a
            // given argument.
            (
                "DEFINE FUNCTION f(x :: INTEGER = toString(1)) = x RETURN f()",
                "Type mismatch: expected to be INTEGER but was STRING",
            ),
        ] {
            let error = err(query);
            assert!(error.contains(sentence), "{query}: {error}");
        }
    }

    /// The admission table's pinned admissions stay admissions: the
    /// numeric pair both directions, null against every declared type,
    /// `ANY`, a union any member satisfies, a list's widening elements,
    /// and every undecided argument (a variable, a parameter) deferring
    /// to the runtime check.
    #[test]
    fn valid_typed_calls_still_lower() {
        for query in [
            // The numeric pair admits both directions (pinned).
            "DEFINE FUNCTION f(x :: INTEGER) = x RETURN f(1.5)",
            "DEFINE FUNCTION g(x :: FLOAT) = x RETURN g(1)",
            // Null fits every declared type; ANY admits everything.
            "DEFINE FUNCTION f(x :: INTEGER) = x RETURN f(null)",
            "DEFINE FUNCTION f(x :: ANY) = x RETURN f(date())",
            // A union admits through any member.
            "DEFINE FUNCTION f(x :: INTEGER | FLOAT) = x RETURN f(1.5)",
            "DEFINE FUNCTION f(x :: STRING | LIST<STRING>) = x RETURN f(trim(' a '))",
            // A list of the declared element kind, elements widening.
            "DEFINE PROCEDURE p(in :: LIST<INTEGER>) :: (r) { RETURN in AS r } \
              CALL p([1]) YIELD r RETURN r",
            "DEFINE PROCEDURE p(in :: LIST<FLOAT>) :: (r) { RETURN in AS r } \
              CALL p([1]) YIELD r RETURN r",
            // An undecided argument (a parameter, a variable) defers: the
            // runtime check owns it.
            "DEFINE PROCEDURE p(in :: LIST<INTEGER>) :: (r) { RETURN in AS r } \
              CALL p($l) YIELD r RETURN r",
            "DEFINE FUNCTION f(x :: INTEGER) = x UNWIND [1] AS a RETURN f(a)",
            // A declared-return call whose kind the type admits.
            "DEFINE FUNCTION f(x :: INTEGER) = x RETURN f(toInteger('1'))",
            "DEFINE FUNCTION f(x :: DURATION) = x RETURN f(duration('P1D'))",
            // A defaulted parameter's matching default.
            "DEFINE FUNCTION f(x :: INTEGER = 2) = x RETURN f()",
        ] {
            parse_and_lower(query).unwrap_or_else(|error| panic!("{query}: {error}"));
        }
    }
}
